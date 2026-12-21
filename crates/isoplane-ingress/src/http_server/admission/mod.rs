//! Execution places transfer to the dispatcher. The transport keeps
//! delivery capacity separately, including while flushing the last frame.
mod queue;
#[cfg(test)]
mod tests;

use crate::metrics::IngressMetrics;
use isoplane_contracts::{
    dispatch::{Cancellation, MatchDeadline, WorkPermit},
    identity::InvocationTarget,
};
use queue::WorkQueue;
use std::sync::Arc;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

/// Listener-wide request budgets shared by applications with demand.
#[derive(Debug, Clone, Copy)]
pub struct AdmissionLimits {
    /// Concurrent guest dispatches. Up to twice this many responses may be delivering.
    pub max_in_flight: usize,
    /// Maximum number of requests waiting for dispatch admission.
    pub max_queued: usize,
}

impl Default for AdmissionLimits {
    fn default() -> Self {
        Self {
            max_in_flight: 256,
            max_queued: 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum HttpAdmissionError {
    #[error("HTTP listener shutting down")]
    Shutdown,
    #[error("HTTP exchange cancelled")]
    Cancelled,
    #[error("latest start elapsed")]
    Expired,
    #[error("HTTP capacity exhausted")]
    Overloaded,
}

/// Only admission can issue this charge. The transport returns it on
/// final flush or connection teardown, independently of execution.
#[must_use = "dropping this permit releases HTTP delivery capacity"]
pub(super) struct DeliveryPermit {
    _slot: OwnedSemaphorePermit,
}

pub(super) struct HttpPermits {
    work: WorkPermit,
    delivery: DeliveryPermit,
}

impl HttpPermits {
    pub(super) fn split(self) -> (WorkPermit, DeliveryPermit) {
        (self.work, self.delivery)
    }
}

#[derive(Clone)]
struct Interest {
    stop: Cancellation,
    cancel: Cancellation,
    deadline: MatchDeadline,
}

impl Interest {
    fn check(&self) -> Result<(), HttpAdmissionError> {
        if self.stop.is_cancelled() {
            return Err(HttpAdmissionError::Shutdown);
        }
        if self.cancel.is_cancelled() {
            return Err(HttpAdmissionError::Cancelled);
        }
        if matches!(self.deadline, MatchDeadline::At(limit) if Instant::now().into_std() >= limit) {
            return Err(HttpAdmissionError::Expired);
        }
        Ok(())
    }

    async fn expiry(&self) {
        match self.deadline {
            MatchDeadline::None => std::future::pending().await,
            MatchDeadline::At(limit) => tokio::time::sleep_until(limit.into()).await,
        }
    }
}

pub(super) struct RequestAdmission {
    work: Arc<WorkQueue>,
    stop: Cancellation,
    deliveries: Arc<Semaphore>,
    metrics: Arc<IngressMetrics>,
}

impl RequestAdmission {
    pub(super) fn new(
        limits: AdmissionLimits,
        metrics: Arc<IngressMetrics>,
        stop: Cancellation,
    ) -> Self {
        let deliveries = limits
            .max_in_flight
            .saturating_mul(2)
            .min(Semaphore::MAX_PERMITS);
        Self {
            work: WorkQueue::new(limits),
            stop,
            deliveries: Arc::new(Semaphore::new(deliveries)),
            metrics,
        }
    }

    pub(super) fn close(&self) {
        self.stop.cancel();
        self.deliveries.close();
        self.work.drain();
    }

    pub(super) async fn admit(
        &self,
        target: &InvocationTarget,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<HttpPermits, HttpAdmissionError> {
        let interest = Interest {
            stop: self.stop.clone(),
            cancel,
            deadline,
        };
        let result = self.acquire(target, &interest).await;
        if matches!(result, Err(HttpAdmissionError::Overloaded)) {
            self.metrics.shed();
        }
        result
    }

    async fn acquire(
        &self,
        target: &InvocationTarget,
        interest: &Interest,
    ) -> Result<HttpPermits, HttpAdmissionError> {
        let (work, wait) = self.work.acquire(target, interest).await?;
        if let Some(wait) = wait {
            self.metrics.queued(wait);
        }
        let delivery = self.deliveries.clone().try_acquire_owned().map_err(|_| {
            interest
                .check()
                .err()
                .unwrap_or(HttpAdmissionError::Overloaded)
        })?;
        interest.check()?;
        Ok(HttpPermits {
            work,
            delivery: DeliveryPermit { _slot: delivery },
        })
    }
}
