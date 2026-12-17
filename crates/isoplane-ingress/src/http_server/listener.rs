use super::headers::strip_connection_headers;
use super::transport::PendingFlush;
use http_body_util::BodyExt;
use hyper::body::{Body as HyperBody, Incoming};
use hyper::{Method, Request};
use isoplane_contracts::dispatch::Cancellation;
use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::streams::HttpBody;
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
    pub(super) head: HttpRequest,
    pub(super) upload: Box<dyn HttpBody>,
    pub(super) can_have_body: bool,
    pub(super) flush: Option<PendingFlush>,
    pub(super) cancel: Cancellation,
}

impl RequestListener {
    pub(super) fn receive(&self, req: Request<Incoming>) -> Exchange {
        let host = match req.headers().get(hyper::header::HOST) {
            Some(header) => header.to_str().ok(),
            None => req.uri().host(),
        };
        let selector = RouteKey::authority(host.unwrap_or_default());
        let (mut parts, body) = req.into_parts();
        let can_have_body = !body.is_end_stream();
        strip_connection_headers(&mut parts.headers);
        let head = HttpRequest {
            method: parts.method.to_string(),
            url: parts.uri.to_string(),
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
            selector,
            method: parts.method,
            head,
            upload: Box::new(UploadBody {
                body,
                deadline: parts.extensions.remove(),
            }),
            can_have_body,
            flush: parts.extensions.remove(),
            cancel: self.shutdown.child_token(),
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

#[derive(Debug, thiserror::Error)]
#[error("request body read failed: {0}")]
struct UploadReadError(hyper::Error);

struct UploadBody {
    body: Incoming,
    deadline: Option<super::UploadDeadline>,
}

#[async_trait::async_trait]
impl HttpBody for UploadBody {
    fn remaining_bytes(&self) -> Option<u64> {
        self.body.size_hint().exact()
    }

    async fn read(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        loop {
            let frame = self.body.frame();
            let next = if let Some(deadline) = &self.deadline {
                tokio::time::timeout(deadline.idle, frame)
                    .await
                    .inspect_err(|_| {
                        deadline.expired.cancel();
                    })?
            } else {
                frame.await
            };
            let Some(frame) = next else { return Ok(None) };
            let frame = frame.map_err(UploadReadError)?;
            if let Ok(bytes) = frame.into_data() {
                if !bytes.is_empty() {
                    return Ok(Some(bytes.to_vec()));
                }
            }
        }
    }
}
