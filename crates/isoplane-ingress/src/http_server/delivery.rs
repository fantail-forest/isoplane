use std::sync::Arc;

use hyper::header::{HeaderValue, RETRY_AFTER};
use hyper::{Response, StatusCode};
use isoplane_contracts::dispatch::{Invocation, Refusal};
use isoplane_providers::application_metadata_source::LookupError;

use super::listener::Exchange;
use super::reply::{guest_stream_response, hold_until_body_end, host_response};
use super::transport::Delivery;
use super::{admission::HttpAdmissionError, Body, HttpError, RequestAdmission};
use crate::application_router::ApplicationRouter;
use crate::metrics::IngressMetrics;

/// Keeps transport capacity and a route pin independently of the engine's work permit.
pub(super) struct ResponseDelivery {
    pub(super) router: ApplicationRouter,
    admission: RequestAdmission,
    metrics: Arc<IngressMetrics>,
}

impl ResponseDelivery {
    pub(super) fn new(
        router: ApplicationRouter,
        admission: RequestAdmission,
        metrics: Arc<IngressMetrics>,
    ) -> Self {
        Self {
            router,
            admission,
            metrics,
        }
    }

    pub(super) fn close(&self) {
        self.admission.close();
    }

    pub(super) async fn open(
        &self,
        exchange: Exchange,
        trace: &mut super::trace::RequestTrace,
    ) -> Result<Response<Body>, HttpError> {
        let span = tracing::Span::current();
        let target = match self.router.resolve(&exchange.selector).await {
            Ok(target) => target,
            Err(LookupError::Unknown | LookupError::Denied) => {
                span.record("refusal", "no_route");
                self.metrics.unrouted();
                return Ok(host_response(StatusCode::NOT_FOUND, &[]));
            }
            Err(LookupError::Unavailable) => {
                span.record("refusal", "lookup_unavailable");
                self.metrics.failed();
                return Ok(host_response(StatusCode::SERVICE_UNAVAILABLE, &[]));
            }
        };
        trace.resolved(&target);
        span.record("app", target.app());
        span.record("version", target.version());
        span.record("tier", tracing::field::debug(target.tier()));
        let (permit, delivery) = match self
            .admission
            .admit(&target, exchange.deadline, exchange.cancel.clone())
            .await
        {
            Ok(permits) => permits.split(),
            Err(reason) => {
                trace.admission(false);
                span.record("refusal", tracing::field::debug(reason));
                return match reason {
                    HttpAdmissionError::Shutdown => Err(HttpError::Shutdown),
                    HttpAdmissionError::Cancelled => Err(HttpError::Disconnected),
                    HttpAdmissionError::Expired => {
                        Ok(host_response(StatusCode::SERVICE_UNAVAILABLE, &[]))
                    }
                    HttpAdmissionError::Overloaded => Ok(overloaded()),
                };
            }
        };
        trace.admission(true);
        self.metrics.note_tier(target.tier());
        let delivery = Delivery::new(exchange.flush, delivery);
        let pin = target.retain();
        let work = Invocation::http(exchange.id, exchange.head, exchange.upload, permit);
        let waiting = exchange.cancel.clone().drop_guard();
        let result = self
            .router
            .dispatch(target, work, exchange.deadline, exchange.cancel)
            .await;
        let response = match result {
            Ok(mut accepted) => {
                self.metrics.accepted();
                match accepted.reply().await {
                    Ok(Some(reply)) => guest_stream_response(&exchange.method, reply).await,
                    Ok(None) | Err(_) => {
                        self.metrics.failed();
                        host_response(StatusCode::BAD_GATEWAY, &[])
                    }
                }
            }
            Err(reason) => refusal_response(reason),
        };
        // From here the reply reader signals abandonment. A suppressed body
        // has already completed the transport's NoBody handshake.
        waiting.disarm();
        Ok(response.map(|body| hold_until_body_end(body, (delivery, pin))))
    }
}

fn overloaded() -> Response<Body> {
    host_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &[(RETRY_AFTER, HeaderValue::from_static("1"))],
    )
}

fn refusal_response(reason: Refusal) -> Response<Body> {
    tracing::Span::current().record("refusal", tracing::field::debug(reason));
    match reason {
        Refusal::Forbidden => host_response(StatusCode::NOT_FOUND, &[]),
        Refusal::Overloaded => overloaded(),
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
