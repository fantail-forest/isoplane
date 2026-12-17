use isoplane_contracts::dispatch::{Cancellation, MatchDeadline, Refusal};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use http_body_util::BodyExt;
use hyper::body::{Body as HyperBody, Incoming};
use hyper::{Request, Response, StatusCode};
use isoplane_contracts::dispatch::Invocation;
use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::identity::InvocationTarget;
use isoplane_contracts::streams::HttpBody;

use crate::headers::strip_connection_headers;
use crate::request::parse_query;
use crate::response::{guest_stream_response, host_response};
use crate::server::{Body, Proxy};

impl Proxy {
    pub(crate) async fn dispatch_http(
        self: &Arc<Self>,
        req: Request<Incoming>,
        target: &InvocationTarget,
        permit: crate::shed::DispatchPermit,
    ) -> Response<Body> {
        let (mut parts, body) = req.into_parts();
        let can_have_body = !body.is_end_stream();
        strip_connection_headers(&mut parts.headers);
        let hreq = HttpRequest {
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
        match self
            .dispatcher
            .dispatch(
                target.clone(),
                Invocation {
                    dispatch_permit: Box::new(permit),
                    request: hreq,
                    body: Box::new(UploadBody {
                        body,
                        deadline: parts.extensions.remove(),
                    }),
                    can_have_body,
                },
                MatchDeadline::None,
                Cancellation::new(),
            )
            .await
        {
            Ok(mut accepted) => match accepted.reply().await {
                Ok(Some(reply)) => guest_stream_response(&parts.method, reply).await,
                Ok(None) | Err(_) => {
                    self.metrics.requests_failed.fetch_add(1, Relaxed);
                    host_response(StatusCode::BAD_GATEWAY, &[])
                }
            },
            Err(refusal) => refusal_response(refusal),
        }
    }
}

fn refusal_response(reason: Refusal) -> Response<Body> {
    use hyper::header::{HeaderValue, RETRY_AFTER};
    tracing::Span::current().record("refusal", tracing::field::debug(reason));
    match reason {
        Refusal::Forbidden => host_response(StatusCode::NOT_FOUND, &[]),
        Refusal::Overloaded => host_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &[(RETRY_AFTER, HeaderValue::from_static("1"))],
        ),
        Refusal::Cancelled => host_response(
            StatusCode::from_u16(499).expect("499 is a valid status"),
            &[],
        ),
        Refusal::BreakerOpen
        | Refusal::BreakerCapacity
        | Refusal::Expired
        | Refusal::StaleTarget
        | Refusal::Unavailable => host_response(StatusCode::SERVICE_UNAVAILABLE, &[]),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("request body read failed: {0}")]
struct UploadReadError(hyper::Error);

struct UploadBody {
    body: Incoming,
    deadline: Option<crate::server::UploadDeadline>,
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
