mod reply;
use super::{
    admission::{DeliveryPermit, HttpAdmissionError, RequestAdmission},
    routes::Routing,
    trace::RequestTrace,
    transport::PendingFlush,
    Body, Exchange, HttpError,
};
use crate::application_router::RouteError;
use crate::metrics::IngressMetrics;
use http_body_util::BodyExt;
use hyper::header::{HeaderValue, RETRY_AFTER};
use hyper::{Method, Response, StatusCode};
use isoplane_contracts::dispatch::{Invocation, Refusal};
use isoplane_contracts::identity::DeliveryLease;
use isoplane_providers::application_metadata_source::LookupError;
use reply::{guest_stream_response, host_response, ReplyBody};
use std::sync::Arc;

/// The method sets one framing rule for guest settlement and completion
/// reporting. An arbitrary extension method need not outlive the request head.
#[derive(Clone, Copy)]
pub(super) enum ResponseFraming {
    Head,
    Connect,
    Ordinary,
}

impl ResponseFraming {
    pub(super) fn for_method(method: &Method) -> Self {
        match *method {
            Method::HEAD => Self::Head,
            Method::CONNECT => Self::Connect,
            _ => Self::Ordinary,
        }
    }

    pub(super) fn permits_body(self, status: StatusCode) -> bool {
        !matches!(self, Self::Head)
            && !(matches!(self, Self::Connect) && status.is_success())
            && !status.is_informational()
            && !matches!(
                status,
                StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
            )
    }
}

/// The work permit has left ingress. The remaining hold covers only
/// delivery. Dropping it queues the transport permit for the final flush.
struct DeliveryHold {
    _route: DeliveryLease,
    flush: PendingFlush,
    permit: Option<DeliveryPermit>,
}

impl Drop for DeliveryHold {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.flush.defer(permit);
        }
    }
}

pub(super) struct ClientReply {
    trace: RequestTrace,
    response: Response<ReplyBody>,
}

impl ClientReply {
    pub(super) fn attempts_exhausted(trace: RequestTrace) -> Self {
        trace.attempts_exhausted();
        Self::local(trace, host_response(StatusCode::SERVICE_UNAVAILABLE))
    }

    fn local(trace: RequestTrace, response: Response<ReplyBody>) -> Self {
        Self { trace, response }
    }

    pub(super) fn commit(self) -> Response<Body> {
        self.trace
            .response(self.response)
            .map(BodyExt::boxed_unsync)
    }
}

pub(super) struct ResponseDelivery {
    routing: Routing,
    admission: RequestAdmission,
    metrics: Arc<IngressMetrics>,
}

impl ResponseDelivery {
    pub(super) fn new(
        routing: Routing,
        admission: RequestAdmission,
        metrics: Arc<IngressMetrics>,
    ) -> Self {
        Self {
            routing,
            admission,
            metrics,
        }
    }

    pub(super) fn close(&self) {
        self.admission.close();
    }

    pub(super) async fn open(&self, exchange: Exchange) -> Result<ClientReply, HttpError> {
        let Exchange {
            selector,
            framing,
            id,
            head,
            upload,
            flush,
            cancel,
            deadline,
            mut trace,
        } = exchange;
        // A reload can occur during lookup or the capacity wait. Snapshot
        // the pair once, then keep all locks out of those waits.
        let router = self.routing.snapshot();
        let Some(router) = router else {
            return Ok(ClientReply::local(
                trace,
                self.failure(LookupError::Unavailable.into()),
            ));
        };
        let target = match router.resolve(&selector).await {
            Ok(target) => target,
            Err(error) => return Ok(ClientReply::local(trace, self.failure(error))),
        };
        trace.resolved(target.identity());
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
                    HttpAdmissionError::Expired => host_response(StatusCode::SERVICE_UNAVAILABLE),
                    HttpAdmissionError::Overloaded => overloaded(),
                };
                return Ok(ClientReply::local(trace, response));
            }
        };
        trace.admission(true);
        let hold = DeliveryHold {
            _route: target.retain(),
            flush,
            permit: Some(delivery),
        };
        let work = Invocation::http(id, head, upload, permit);
        let waiting = cancel.clone().drop_guard();
        let response = match router.dispatch(target, work, deadline, cancel).await {
            Ok(mut accepted) => {
                self.metrics.accepted();
                match accepted.reply().await {
                    Ok(Some(reply)) => guest_stream_response(framing, reply).await,
                    Ok(None) | Err(_) => {
                        self.metrics.failed();
                        host_response(StatusCode::BAD_GATEWAY)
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
            response: response.map(|body| body.hold(hold)),
        })
    }

    fn failure(&self, error: RouteError) -> Response<ReplyBody> {
        use RouteError::{Lookup, Refused};
        tracing::Span::current().record("refusal", tracing::field::debug(&error));
        match error {
            Lookup(LookupError::Unknown | LookupError::Denied) | Refused(Refusal::Forbidden) => {
                self.metrics.unrouted();
                host_response(StatusCode::NOT_FOUND)
            }
            Lookup(LookupError::Unavailable) => {
                self.metrics.failed();
                host_response(StatusCode::SERVICE_UNAVAILABLE)
            }
            Refused(Refusal::Overloaded | Refusal::Capacity) => overloaded(),
            Refused(Refusal::Cancelled) => {
                host_response(StatusCode::from_u16(499).expect("499 is a valid status"))
            }
            Refused(
                Refusal::BreakerOpen
                | Refusal::BreakerCapacity
                | Refusal::Expired
                | Refusal::StaleTarget
                | Refusal::Unavailable,
            ) => host_response(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
}

fn overloaded() -> Response<ReplyBody> {
    let mut response = host_response(StatusCode::SERVICE_UNAVAILABLE);
    response.headers_mut().insert(
        RETRY_AFTER,
        HeaderValue::from_static(isoplane_contracts::dispatch::OVERLOAD_RETRY_SECONDS),
    );
    response
}
