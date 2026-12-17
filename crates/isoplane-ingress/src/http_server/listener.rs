use super::headers::strip_connection_headers;
use super::transport::PendingFlush;
use http_body_util::BodyExt;
use hyper::body::{Body as HyperBody, Incoming};
use hyper::{Method, Request};
use isoplane_contracts::dispatch::{Cancellation, MatchDeadline};
use isoplane_contracts::identity::InvocationId;
use isoplane_contracts::streams::BodyReader;
use isoplane_contracts::streams::{HttpHead, StreamError, Upload};
use isoplane_providers::application_metadata_source::RouteKey;

/// Owns transport lifetime and translates only the head on receipt. Hyper
/// checks framing before calling the service. The upload remains pull-driven.
#[derive(Default)]
pub(super) struct RequestListener {
    pub(super) shutdown: Cancellation,
    pub(super) transports: tokio_util::task::TaskTracker,
}

pub(super) struct Exchange {
    pub(super) selector: RouteKey,
    pub(super) method: Method,
    pub(super) id: InvocationId,
    pub(super) head: HttpHead,
    pub(super) upload: Upload,
    pub(super) flush: Option<PendingFlush>,
    pub(super) cancel: Cancellation,
    pub(super) deadline: MatchDeadline,
}

impl RequestListener {
    pub(super) fn receive(&self, id: InvocationId, req: Request<Incoming>) -> Exchange {
        let host = match req.headers().get(hyper::header::HOST) {
            Some(header) => header.to_str().ok(),
            None => req.uri().host(),
        };
        let selector = RouteKey::authority(host.unwrap_or_default());
        let (mut parts, body) = req.into_parts();
        let can_have_body = !body.is_end_stream();
        strip_connection_headers(&mut parts.headers);
        let head = HttpHead {
            method: parts.method.to_string(),
            uri: parts.uri.to_string(),
            path: parts.uri.path().to_string(),
            query: parts.uri.query().map(parse_query).unwrap_or_default(),
            headers: parts
                .headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                    )
                })
                .collect(),
        };

        Exchange {
            id,
            selector,
            method: parts.method,
            head,
            upload: Upload {
                possible: can_have_body,
                reader: Box::new(UploadBody {
                    body,
                    deadline: parts.extensions.remove(),
                }),
            },
            flush: parts.extensions.remove(),
            cancel: self.shutdown.child_token(),
            // Only the embedding adapter can provide a placement deadline.
            deadline: parts.extensions.remove().unwrap_or_default(),
        }
    }
}

fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (kv.to_string(), String::new()),
        })
        .collect()
}

fn classify(error: hyper::Error) -> StreamError {
    if error.is_closed() || error.is_incomplete_message() || error.is_canceled() {
        StreamError::Disconnected
    } else {
        StreamError::Io(std::io::Error::other(error))
    }
}

struct UploadBody {
    body: Incoming,
    deadline: Option<super::UploadDeadline>,
}

#[async_trait::async_trait]
impl BodyReader for UploadBody {
    fn remaining_bytes(&self) -> Option<u64> {
        self.body.size_hint().exact()
    }

    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        loop {
            let frame = self.body.frame();
            let next = if let Some(deadline) = &self.deadline {
                tokio::time::timeout(deadline.idle, frame)
                    .await
                    .inspect_err(|_| {
                        deadline.expired.cancel();
                    })
                    .map_err(|_| StreamError::UploadTimeout)?
            } else {
                frame.await
            };
            let Some(frame) = next else { return Ok(None) };
            let frame = frame.map_err(classify)?;
            if let Ok(bytes) = frame.into_data() {
                if !bytes.is_empty() {
                    return Ok(Some(bytes.to_vec()));
                }
            }
        }
    }
}
