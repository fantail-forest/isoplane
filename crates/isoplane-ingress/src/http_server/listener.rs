use super::headers::strip_connection_headers;
use super::transport::PendingFlush;
use super::{
    delivery::{ClientReply, ResponseDelivery},
    trace::RequestTrace,
    HttpError,
};
use crate::IngressMetrics;
use http_body_util::BodyExt;
use hyper::body::{Body as HyperBody, Incoming};
use hyper::{Method, Request};
use isoplane_contracts::dispatch::{Cancellation, MatchDeadline};
use isoplane_contracts::identity::InvocationId;
use isoplane_contracts::observation::ExecutionObserver;
use isoplane_contracts::streams::BodyReader;
use isoplane_contracts::streams::{HttpHead, StreamError, Upload};
use isoplane_providers::application_metadata_source::RouteKey;
use std::sync::Arc;
use tracing::Instrument;

/// Owns transport lifetime and translates only the head on receipt. Hyper
/// checks framing before calling the service. The upload remains pull-driven.
pub(super) struct RequestListener {
    stop: Cancellation,
    delivery: ResponseDelivery,
    observer: Arc<dyn ExecutionObserver>,
    metrics: Arc<IngressMetrics>,
}

/// A validated head and a single lazy upload. The server alone sets
/// attribution, cancellation and the optional host-supplied latest start.
pub(super) struct Exchange {
    pub(super) trace: RequestTrace,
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
    pub(super) fn new(
        delivery: ResponseDelivery,
        stop: Cancellation,
        observer: Arc<dyn ExecutionObserver>,
        metrics: Arc<IngressMetrics>,
    ) -> Self {
        Self {
            delivery,
            stop,
            observer,
            metrics,
        }
    }

    pub(super) fn close(&self) {
        self.stop.cancel();
        self.delivery.close();
    }

    pub(super) async fn handle(&self, req: Request<Incoming>) -> Result<ClientReply, HttpError> {
        if self.stop.is_cancelled() {
            return Err(HttpError::Shutdown);
        }
        let id = InvocationId::issue();
        self.metrics.received(self.delivery.generation());
        let trace = RequestTrace::new(&req, self.observer.clone(), self.metrics.clone(), id);
        let Some(id) = id else {
            trace.span().record("refusal", "attempts_exhausted");
            self.metrics.failed();
            return Ok(ClientReply::local(
                trace,
                super::reply::host_response(hyper::StatusCode::SERVICE_UNAVAILABLE, &[]),
            ));
        };
        let span = trace.span();
        let cancel = self.stop.child_token();
        let exchange = Self::receive(id, req, cancel.clone(), trace);
        tokio::select! {
            biased;
            ()=self.stop.cancelled()=>Err(HttpError::Shutdown),
            ()=cancel.cancelled()=>Err(HttpError::Disconnected),
            // Reading an upload can signal cancellation and settle the
            // dispatcher on the very same poll. Never commit its fallback.
            result=self.delivery.open(exchange).instrument(span)=>{
                if self.stop.is_cancelled() {
                    Err(HttpError::Shutdown)
                } else if cancel.is_cancelled() {
                    Err(HttpError::Disconnected)
                } else {
                    result
                }
            },
        }
    }

    fn receive(
        id: InvocationId,
        req: Request<Incoming>,
        cancel: Cancellation,
        trace: RequestTrace,
    ) -> Exchange {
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
            trace,
            selector,
            method: parts.method,
            head,
            upload: Upload {
                possible: can_have_body,
                reader: Box::new(UploadBody {
                    cancel: cancel.clone(),
                    body,
                    deadline: parts.extensions.remove(),
                }),
            },
            flush: parts.extensions.remove(),
            cancel,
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
    cancel: Cancellation,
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
                        self.cancel.cancel();
                    })
                    .map_err(|_| StreamError::UploadTimeout)?
            } else {
                frame.await
            };
            let Some(frame) = next else { return Ok(None) };
            let frame = frame
                .map_err(classify)
                .inspect_err(|_| self.cancel.cancel())?;
            if let Ok(bytes) = frame.into_data() {
                if !bytes.is_empty() {
                    return Ok(Some(bytes.to_vec()));
                }
            }
        }
    }
}
