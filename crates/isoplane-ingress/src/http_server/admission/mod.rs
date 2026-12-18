//! Execution places transfer to the dispatcher. The transport keeps
//! delivery capacity separately, including while flushing the last frame.
mod queue;
#[cfg(test)]
mod tests;

use crate::metrics::IngressMetrics;
use isoplane_contracts::{
    dispatch::{Cancellation, MatchDeadline, WorkPermit},
    identity::{ApplicationId, InvocationTarget},
};
use parking_lot::Mutex;
use queue::{Backlog, Entry, Reservation};
use std::sync::Arc;
use tokio::{
    sync::{oneshot, OwnedSemaphorePermit, Semaphore},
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
    cancel: Cancellation,
    deadline: MatchDeadline,
}

impl Interest {
    fn check(&self, stop: &Cancellation) -> Result<(), HttpAdmissionError> {
        if stop.is_cancelled() {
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

type Grant = Result<WorkCharge, HttpAdmissionError>;

struct WorkCapacity {
    backlog: Mutex<Backlog>,
    stop: Cancellation,
}

/// The channel carries the place itself. A receiver dropped after grant
/// returns it exactly like a dispatcher that refused the invocation.
struct WorkCharge {
    capacity: Arc<WorkCapacity>,
    app: Option<ApplicationId>,
}

impl Drop for WorkCharge {
    fn drop(&mut self) {
        if let Some(app) = self.app.take() {
            self.capacity.release(app);
        }
    }
}

struct Pending {
    reservation: Reservation,
    capacity: Arc<WorkCapacity>,
    grant: oneshot::Receiver<Grant>,
}

impl Pending {
    async fn receive(mut self, interest: &Interest) -> Grant {
        tokio::select! {
            biased;
            () = self.capacity.stop.cancelled() => Err(HttpAdmissionError::Shutdown),
            () = interest.cancel.cancelled() => Err(HttpAdmissionError::Cancelled),
            () = interest.expiry() => Err(HttpAdmissionError::Expired),
            result = &mut self.grant => result.unwrap_or(Err(HttpAdmissionError::Shutdown)),
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // A grant or displacement has already removed this reservation.
        let withdrawn = self.capacity.backlog.lock().withdraw(&self.reservation);
        drop(withdrawn);
    }
}

impl WorkCapacity {
    fn permit(self: &Arc<Self>, app: ApplicationId) -> WorkCharge {
        WorkCharge {
            capacity: self.clone(),
            app: Some(app),
        }
    }

    fn release(self: &Arc<Self>, mut app: ApplicationId) {
        // Wake outside the lock. If a receiver closes concurrently, carry
        // its unclaimed place forward iteratively, even for a long queue.
        loop {
            let transfer = self.backlog.lock().release(&app, &self.stop);
            for refusal in transfer.refused {
                refusal.send();
            }
            let Some((recipient, send)) = transfer.next else {
                return;
            };
            let Err(Ok(mut missed)) = send.send(Ok(self.permit(recipient))) else {
                return;
            };
            let Some(returned) = missed.app.take() else {
                return;
            };
            app = returned;
        }
    }
}

pub(super) struct RequestAdmission {
    work: Arc<WorkCapacity>,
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
            work: Arc::new(WorkCapacity {
                backlog: Mutex::new(Backlog::new(limits)),
                stop,
            }),
            deliveries: Arc::new(Semaphore::new(deliveries)),
            metrics,
        }
    }

    pub(super) fn close(&self) {
        self.work.stop.cancel();
        self.deliveries.close();
        let waiting = self.work.backlog.lock().drain();
        for refused in waiting {
            refused.send();
        }
    }

    pub(super) async fn admit(
        &self,
        target: &InvocationTarget,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<HttpPermits, HttpAdmissionError> {
        let interest = Interest { cancel, deadline };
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
        let entry = self
            .work
            .backlog
            .lock()
            .enter(target, interest, &self.work.stop)?;
        let work = match entry {
            Entry::Running(app) => self.work.permit(app),
            Entry::Waiting {
                reservation,
                grant,
                displaced,
                started,
            } => {
                if let Some(refused) = displaced {
                    refused.send();
                }
                let waiter = Pending {
                    capacity: self.work.clone(),
                    reservation,
                    grant,
                };
                let work = waiter.receive(interest).await?;
                interest.check(&self.work.stop)?;
                if let Some(wait) = Instant::now().checked_duration_since(started) {
                    self.metrics.queued(wait);
                }
                work
            }
        };
        interest.check(&self.work.stop)?;
        let delivery = self.deliveries.clone().try_acquire_owned().map_err(|_| {
            interest
                .check(&self.work.stop)
                .err()
                .unwrap_or(HttpAdmissionError::Overloaded)
        })?;
        interest.check(&self.work.stop)?;
        Ok(HttpPermits {
            work: WorkPermit::hold(target, Box::new(work)),
            delivery: DeliveryPermit { _slot: delivery },
        })
    }
}
