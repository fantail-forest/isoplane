use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Buf;
use hyper::body::{Body, Frame, SizeHint};
use hyper::{Method, Response, StatusCode};
use isoplane_contracts::identity::{InvocationId, RequestId, TargetIdentity};
use isoplane_contracts::observation::{
    DeliveryOutcome, ExecutionEvent, ExecutionObserver, HttpEvent, HttpPhase,
};
use std::sync::Arc;
use std::time::Instant;

/// A server binds one sink to its counters. Only a per-request trace
/// follows the head into admission and response delivery.
pub(super) struct RequestReports {
    metrics: Arc<crate::IngressMetrics>,
    observer: Arc<dyn ExecutionObserver>,
}

/// Owns a local request span until its response body ends, fails, or is dropped.
pub(super) struct RequestTrace {
    reports: Arc<RequestReports>,
    span: tracing::Span,
    request: RequestId,
    started: Instant,
    target: Option<TargetIdentity>,
    invocation: Option<InvocationId>,
    committed: Option<u16>,
    finished: bool,
    head_request: bool,
}

impl RequestReports {
    pub(super) fn new(
        observer: Arc<dyn ExecutionObserver>,
        metrics: Arc<crate::IngressMetrics>,
    ) -> Self {
        Self { metrics, observer }
    }

    pub(super) fn begin(
        self: &Arc<Self>,
        method: &Method,
        invocation: Option<InvocationId>,
    ) -> RequestTrace {
        let id = RequestId::issue();
        let trace = RequestTrace {
            reports: self.clone(),
            request: id,
            started: Instant::now(),
            invocation,
            target: None,
            committed: None,
            span: tracing::info_span!(parent: None, "request", request_id = %id, invocation = tracing::field::Empty, registration = tracing::field::Empty,
                app = tracing::field::Empty, version = tracing::field::Empty, tier = tracing::field::Empty,
                refusal = tracing::field::Empty, status = tracing::field::Empty, outcome = tracing::field::Empty),
            finished: false,
            head_request: method == Method::HEAD,
        };
        if let Some(id) = invocation {
            trace.span.record("invocation", tracing::field::display(id));
        }
        trace.report(HttpPhase::Received);
        trace
    }
}

impl RequestTrace {
    pub(super) fn attempts_exhausted(&self) {
        self.reports.metrics.received(0);
        self.span.record("refusal", "attempts_exhausted");
        self.reports.metrics.failed();
    }

    pub(super) fn resolved(&mut self, target: &TargetIdentity) {
        self.span.record("app", target.revision().app.as_str());
        self.span
            .record("version", target.revision().version.as_str());
        self.target = Some(target.clone());
        if let TargetIdentity::Local {
            registration, tier, ..
        } = target
        {
            self.span.record("tier", tracing::field::debug(tier));
            self.span
                .record("registration", tracing::field::debug(registration.id()));
        }
    }

    pub(super) fn admission(&self, accepted: bool) {
        if let (true, Some(TargetIdentity::Local { tier, .. })) = (accepted, &self.target) {
            self.reports.metrics.note_tier(*tier);
        }
        self.report(HttpPhase::Admission { accepted });
    }

    fn report(&self, phase: HttpPhase) {
        let observed = Instant::now();
        let elapsed = observed.checked_duration_since(self.started);
        if let (HttpPhase::Delivery { .. }, Some(duration)) = (phase, elapsed) {
            self.reports.metrics.finished(duration);
        }
        let event = ExecutionEvent::Http(HttpEvent {
            request: self.request,
            invocation: self.invocation,
            target: self.target.clone(),
            observed,
            elapsed_ns: elapsed.and_then(|duration| duration.as_nanos().try_into().ok()),
            phase,
        });
        // The observer owns drop accounting. A reporter fault, even during
        // body destruction, cannot affect the response or trigger a retry.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.reports.observer.try_record(event)
        }))
        .is_err()
        {
            tracing::error!("HTTP observation failed");
        }
    }

    /// The current process's span; it is never propagated as a remote trace parent.
    pub(super) fn span(&self) -> tracing::Span {
        self.span.clone()
    }

    /// Retain this request through response framing, including early body cancellation.
    pub(super) fn response<B: Body + Unpin>(
        mut self,
        response: Response<B>,
    ) -> Response<TracedBody<B>> {
        self.reports.metrics.committed(response.status());
        self.committed = Some(response.status().as_u16());
        self.span.record("status", response.status().as_u16());
        let bodyless = self.head_request
            || response.status().is_informational()
            || matches!(
                response.status(),
                StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
            );
        response.map(|inner| TracedBody {
            remaining_bytes: if bodyless {
                Some(0)
            } else {
                inner.size_hint().exact()
            },
            inner,
            trace: self,
        })
    }

    fn finish(&mut self, outcome: DeliveryOutcome) {
        if !self.finished {
            self.finished = true;
            self.report(HttpPhase::Delivery {
                committed: self.committed,
                outcome,
            });
            let outcome = outcome.label();
            self.span.record("outcome", outcome);
            self.span
                .in_scope(|| tracing::info!(event = "http_request_complete", outcome));
            self.span = tracing::Span::none();
        }
    }
}

impl Drop for RequestTrace {
    fn drop(&mut self) {
        self.finish(DeliveryOutcome::Cancelled);
    }
}

/// HTTP body ownership that records completion without observing body contents.
pub(super) struct TracedBody<B: Body + Unpin> {
    inner: B,
    trace: RequestTrace,
    remaining_bytes: Option<u64>,
}

impl<B: Body + Unpin> Body for TracedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let result = this
            .trace
            .span
            .in_scope(|| Pin::new(&mut this.inner).poll_frame(cx));
        match &result {
            Poll::Ready(Some(Err(_))) => this.trace.finish(DeliveryOutcome::BodyError),
            Poll::Ready(None) => this.trace.finish(DeliveryOutcome::Complete),
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(remaining), Some(data)) = (&mut this.remaining_bytes, frame.data_ref())
                {
                    *remaining = remaining.saturating_sub(data.remaining() as u64);
                }
                if this.remaining_bytes == Some(0) || this.inner.is_end_stream() {
                    this.trace.finish(DeliveryOutcome::Complete);
                }
            }
            Poll::Pending => {}
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl<B: Body + Unpin> Drop for TracedBody<B> {
    fn drop(&mut self) {
        if self.remaining_bytes == Some(0) || self.inner.is_end_stream() {
            self.trace.finish(DeliveryOutcome::Complete);
        }
    }
}

#[cfg(test)]
mod tests;
