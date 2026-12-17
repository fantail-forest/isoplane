use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use hyper::header::{HeaderValue, RETRY_AFTER};
use hyper::{Response, StatusCode};
use isoplane_contracts::dispatch::{Invocation, MatchDeadline, Refusal};
use isoplane_providers::application_metadata_source::LookupError;

use super::listener::Exchange;
use super::reply::{guest_stream_response, hold_until_body_end, host_response};
use super::transport::Delivery;
use super::{Body, RequestAdmission};
use crate::application_router::ApplicationRouter;
use crate::metrics::IngressMetrics;

/// Keeps transport capacity and a route pin independently of the engine's work permit.
pub(super) struct ResponseDelivery {
    pub(super) router: ApplicationRouter,
    admission: Arc<RequestAdmission>,
    metrics: Arc<IngressMetrics>,
}

impl ResponseDelivery {
    pub(super) fn new(
        router: ApplicationRouter,
        admission: Arc<RequestAdmission>,
        metrics: Arc<IngressMetrics>,
    ) -> Self {
        Self {
            router,
            admission,
            metrics,
        }
    }

    pub(super) async fn deliver(
        &self,
        exchange: Exchange,
        trace: &mut super::trace::RequestTrace,
    ) -> Response<Body> {
        let span = tracing::Span::current();
        let target = match self.router.resolve(&exchange.selector).await {
            Ok(target) => target,
            Err(LookupError::Unknown | LookupError::Denied) => {
                span.record("refusal", "no_route");
                self.metrics.requests_404.fetch_add(1, Relaxed);
                return host_response(StatusCode::NOT_FOUND, &[]);
            }
            Err(LookupError::Unavailable) => {
                span.record("refusal", "lookup_unavailable");
                self.metrics.requests_failed.fetch_add(1, Relaxed);
                return host_response(StatusCode::SERVICE_UNAVAILABLE, &[]);
            }
        };
        trace.resolved(&target);
        span.record("app", target.app());
        span.record("version", target.version());
        span.record("tier", tracing::field::debug(target.tier()));
        let Some(admission) = self.admission.admit(target.app()).await else {
            trace.admission(false);
            span.record("refusal", "overloaded");
            return host_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &[(RETRY_AFTER, HeaderValue::from_static("1"))],
            );
        };
        trace.admission(true);
        self.metrics.note_tier(target.tier());
        let delivery = Delivery::new(exchange.flush, admission.delivery);
        let pin = target.retain();
        let work = Invocation::http(
            exchange.id,
            exchange.head,
            exchange.upload,
            Box::new(admission.dispatch),
        );
        let waiting = exchange.cancel.clone().drop_guard();
        let result = self
            .router
            .dispatch(target, work, MatchDeadline::None, exchange.cancel)
            .await;
        let response = match result {
            Ok(mut accepted) => {
                self.metrics.accepted.fetch_add(1, Relaxed);
                match accepted.reply().await {
                    Ok(Some(reply)) => guest_stream_response(&exchange.method, reply).await,
                    Ok(None) | Err(_) => {
                        self.metrics.requests_failed.fetch_add(1, Relaxed);
                        host_response(StatusCode::BAD_GATEWAY, &[])
                    }
                }
            }
            Err(reason) => refusal_response(reason),
        };
        // From here the reply reader signals abandonment. A suppressed body
        // has already completed the transport's NoBody handshake.
        waiting.disarm();
        response.map(|body| hold_until_body_end(body, (delivery, pin)))
    }
}

fn refusal_response(reason: Refusal) -> Response<Body> {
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
