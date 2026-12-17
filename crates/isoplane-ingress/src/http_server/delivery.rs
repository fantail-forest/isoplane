use super::{
    admission::{HttpAdmissionError, RequestAdmission},
    listener::Exchange,
    reply::{guest_stream_response, hold_until_body_end, host_response},
    trace::RequestTrace,
    transport::Delivery,
    Body, HttpError,
};
use crate::application_router::{ApplicationRouter, RouteError};
use crate::metrics::IngressMetrics;
use http_body_util::BodyExt;
use hyper::header::{HeaderValue, RETRY_AFTER};
use hyper::{Response, StatusCode};
use isoplane_contracts::dispatch::{Invocation, Refusal};
use isoplane_providers::application_metadata_source::LookupError;
use std::sync::Arc;

/// The work permit has left ingress. The remaining hold covers only
/// delivery. Dropping it queues the transport permit for the final flush.
struct DeliveryHold {
    _route: Arc<dyn Send + Sync>,
    _transport: Delivery,
}

pub(super) struct ClientReply {
    trace: RequestTrace,
    response: Response<Body>,
    hold: Option<DeliveryHold>,
}

impl ClientReply {
    pub(super) fn local(trace: RequestTrace, response: Response<Body>) -> Self {
        Self {
            trace,
            response,
            hold: None,
        }
    }

    pub(super) fn commit(self) -> Response<Body> {
        let response = match self.hold {
            Some(hold) => self.response.map(|body| hold_until_body_end(body, hold)),
            None => self.response,
        };
        self.trace.response(response).map(BodyExt::boxed_unsync)
    }
}

pub(super) struct ResponseDelivery {
    router: ApplicationRouter,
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

    pub(super) fn generation(&self) -> u64 {
        self.router.generation()
    }

    pub(super) async fn open(&self, exchange: Exchange) -> Result<ClientReply, HttpError> {
        let Exchange {
            selector,
            method,
            id,
            head,
            upload,
            flush,
            cancel,
            deadline,
            mut trace,
        } = exchange;
        let target = match self.router.resolve(&selector).await {
            Ok(target) => target,
            Err(error) => return Ok(ClientReply::local(trace, self.failure(error))),
        };
        trace.resolved(&target);
        let (permit, delivery) = match self
            .admission
            .admit(&target, deadline, cancel.clone())
            .await
        {
            Ok(permits) => permits.split(),
            Err(error) => {
                trace.admission(false);
                trace.span().record("refusal", tracing::field::debug(error));
                let response = match error {
                    HttpAdmissionError::Shutdown => return Err(HttpError::Shutdown),
                    HttpAdmissionError::Cancelled => return Err(HttpError::Disconnected),
                    HttpAdmissionError::Expired => {
                        host_response(StatusCode::SERVICE_UNAVAILABLE, &[])
                    }
                    HttpAdmissionError::Overloaded => overloaded(),
                };
                return Ok(ClientReply::local(trace, response));
            }
        };
        trace.admission(true);
        self.metrics.note_tier(target.tier());
        let hold = DeliveryHold {
            _route: target.retain(),
            _transport: Delivery::new(flush, delivery),
        };
        let work = Invocation::http(id, head, upload, permit);
        let waiting = cancel.clone().drop_guard();
        let response = match self.router.dispatch(target, work, deadline, cancel).await {
            Ok(mut accepted) => {
                self.metrics.accepted();
                match accepted.reply().await {
                    Ok(Some(reply)) => guest_stream_response(&method, reply).await,
                    Ok(None) | Err(_) => {
                        self.metrics.failed();
                        host_response(StatusCode::BAD_GATEWAY, &[])
                    }
                }
            }
            Err(error) => self.failure(error),
        };
        // A streamed reply now cancels through its reader. A suppressed
        // reply has already awaited the complete NoBody settlement.
        waiting.disarm();
        Ok(ClientReply {
            trace,
            response,
            hold: Some(hold),
        })
    }

    fn failure(&self, error: RouteError) -> Response<Body> {
        use RouteError::{Lookup, Refused};
        tracing::Span::current().record("refusal", tracing::field::debug(&error));
        match error {
            Lookup(LookupError::Unknown | LookupError::Denied) | Refused(Refusal::Forbidden) => {
                self.metrics.unrouted();
                host_response(StatusCode::NOT_FOUND, &[])
            }
            Lookup(LookupError::Unavailable) => {
                self.metrics.failed();
                host_response(StatusCode::SERVICE_UNAVAILABLE, &[])
            }
            Refused(Refusal::Overloaded | Refusal::Capacity) => overloaded(),
            Refused(Refusal::Cancelled) => host_response(
                StatusCode::from_u16(499).expect("499 is a valid status"),
                &[],
            ),
            Refused(
                Refusal::BreakerOpen
                | Refusal::BreakerCapacity
                | Refusal::Expired
                | Refusal::StaleTarget
                | Refusal::Unavailable,
            ) => host_response(StatusCode::SERVICE_UNAVAILABLE, &[]),
        }
    }
}

fn overloaded() -> Response<Body> {
    host_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &[(
            RETRY_AFTER,
            HeaderValue::from_static(isoplane_contracts::dispatch::OVERLOAD_RETRY_SECONDS),
        )],
    )
}
