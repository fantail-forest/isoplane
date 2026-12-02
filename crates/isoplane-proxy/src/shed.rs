use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::metrics::ProxyMetrics;

/// Node-wide request budgets. Shared hosts allow each application half of each budget, rounded up.
#[derive(Debug, Clone, Copy)]
pub struct ShedConfig {
    /// Concurrent guest dispatches. Up to twice this many responses may be delivering.
    pub max_in_flight: usize,
    /// Requests waiting for dispatch admission. A full queue sheds new waiters.
    pub max_queued: usize,
}

impl Default for ShedConfig {
    fn default() -> Self {
        ShedConfig {
            max_in_flight: 256,
            max_queued: 1024,
        }
    }
}

struct Budget {
    dispatch: Arc<Semaphore>,
    queue: Semaphore,
    delivery: Arc<Semaphore>,
}

impl Budget {
    fn new(dispatch: usize, queue: usize, delivery: usize) -> Self {
        Self {
            dispatch: Arc::new(Semaphore::new(dispatch)),
            queue: Semaphore::new(queue),
            delivery: Arc::new(Semaphore::new(delivery)),
        }
    }
}

struct ApplicationBudget {
    dispatch: Arc<ApplicationLimit>,
    queue: Arc<ApplicationLimit>,
    delivery: Arc<ApplicationLimit>,
}

struct ApplicationLimit {
    capacity: Semaphore,
    borrowed: Mutex<usize>,
}

impl ApplicationLimit {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity: Semaphore::new(capacity),
            borrowed: Mutex::new(0),
        })
    }

    fn try_acquire(self: &Arc<Self>, can_borrow: bool) -> Option<ApplicationPermit> {
        let mut borrowed = self.borrowed.lock();
        if let Ok(permit) = self.capacity.try_acquire() {
            permit.forget();
        } else if can_borrow {
            *borrowed += 1;
        } else {
            return None;
        }
        Some(ApplicationPermit(self.clone()))
    }

    async fn acquire(self: &Arc<Self>, can_borrow: bool) -> Option<ApplicationPermit> {
        if can_borrow {
            return self.try_acquire(true);
        }
        self.capacity.acquire().await.ok()?.forget();
        Some(ApplicationPermit(self.clone()))
    }
}

struct ApplicationPermit(Arc<ApplicationLimit>);

impl Drop for ApplicationPermit {
    fn drop(&mut self) {
        // Any completion repays the outstanding loan before another request can spend it.
        let mut borrowed = self.0.borrowed.lock();
        if *borrowed > 0 {
            *borrowed -= 1;
        } else {
            self.0.capacity.add_permits(1);
        }
    }
}

/// Joint node and application admission for routed requests.
pub struct AdmissionControl {
    node: Budget,
    apps: Mutex<HashMap<String, Arc<ApplicationBudget>>>,
    cfg: ShedConfig,
    metrics: Arc<ProxyMetrics>,
}

pub(crate) struct Admission {
    pub(crate) dispatch: Permits,
    pub(crate) delivery: Permits,
}

pub(crate) struct Permits {
    _app: ApplicationPermit,
    _node: OwnedSemaphorePermit,
    _budget: Arc<ApplicationBudget>,
}

impl AdmissionControl {
    /// Creates the dispatch and delivery budgets used by one proxy.
    pub fn new(cfg: ShedConfig, metrics: Arc<ProxyMetrics>) -> Self {
        // Allow a draining response alongside each active dispatch.
        let deliveries = cfg
            .max_in_flight
            .saturating_mul(2)
            .min(Semaphore::MAX_PERMITS);
        Self {
            node: Budget::new(cfg.max_in_flight, cfg.max_queued, deliveries),
            apps: Mutex::new(HashMap::new()),
            cfg,
            metrics,
        }
    }

    fn application(&self, app: &str) -> Arc<ApplicationBudget> {
        let mut apps = self.apps.lock();
        if let Some(budget) = apps.get(app) {
            return budget.clone();
        }
        if apps.len() == apps.capacity() {
            apps.retain(|_, entry| Arc::strong_count(entry) > 1);
        }
        let budget = Arc::new(ApplicationBudget {
            dispatch: ApplicationLimit::new(self.cfg.max_in_flight.div_ceil(2)),
            queue: ApplicationLimit::new(self.cfg.max_queued.div_ceil(2)),
            delivery: ApplicationLimit::new(self.cfg.max_in_flight),
        });
        apps.insert(app.to_owned(), budget.clone());
        budget
    }

    async fn reserve(&self, app: &str, sole_application: impl Fn() -> bool) -> Option<Admission> {
        let budget = self.application(app);
        let fast = || {
            Some((
                budget.dispatch.try_acquire(sole_application())?,
                self.node.dispatch.clone().try_acquire_owned().ok()?,
            ))
        };
        let (app_dispatch, node_dispatch) = match fast() {
            Some(slots) => slots,
            None => {
                let _app_queue = budget.queue.try_acquire(sole_application())?;
                let _node_queue = self.node.queue.try_acquire().ok()?;
                let started = Instant::now();
                let app = budget.dispatch.acquire(sole_application()).await?;
                let node = self.node.dispatch.clone().acquire_owned().await.ok()?;
                self.metrics.admission_wait.record(started.elapsed());
                (app, node)
            }
        };
        Some(Admission {
            delivery: Permits {
                _app: budget.delivery.try_acquire(sole_application())?,
                _node: self.node.delivery.clone().try_acquire_owned().ok()?,
                _budget: budget.clone(),
            },
            dispatch: Permits {
                _app: app_dispatch,
                _node: node_dispatch,
                _budget: budget,
            },
        })
    }

    pub(crate) async fn admit(
        &self,
        app: &str,
        sole_application: impl Fn() -> bool,
    ) -> Option<Admission> {
        let admission = self.reserve(app, sole_application).await;
        if admission.is_none() {
            self.metrics.requests_shed.fetch_add(1, Ordering::Relaxed);
        }
        admission
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_single_application_can_borrow_all_dispatch_permits_until_a_peer_arrives() {
        let ac = AdmissionControl::new(
            ShedConfig {
                max_in_flight: 2,
                max_queued: 0,
            },
            Arc::new(ProxyMetrics::new()),
        );
        for borrowed_finishes_first in [false, true] {
            let first = ac.admit("a", || true).await.unwrap();
            let borrowed = ac.admit("a", || true).await.unwrap();
            assert!(ac.admit("a", || true).await.is_none());
            let remaining = if borrowed_finishes_first {
                drop(borrowed);
                first
            } else {
                drop(first);
                borrowed
            };
            assert!(ac.admit("a", || false).await.is_none());
            let _second_application = ac.admit("b", || false).await.unwrap();
            drop(remaining);
        }
    }

    #[tokio::test]
    async fn a_queued_request_rechecks_borrowing_before_claiming_delivery() {
        let ac = AdmissionControl::new(
            ShedConfig {
                max_in_flight: 1,
                max_queued: 1,
            },
            Arc::new(ProxyMetrics::new()),
        );
        let sole = std::cell::Cell::new(true);
        let first = ac.admit("a", || sole.get()).await.unwrap();
        let mut queued = Box::pin(ac.admit("a", || sole.get()));
        assert!(futures::poll!(&mut queued).is_pending());
        sole.set(false);
        drop(first.dispatch);
        assert!(queued.await.is_none());
        let _peer = ac.admit("b", || false).await.unwrap();
        drop(first.delivery);
    }

    #[tokio::test]
    async fn draining_deliveries_above_the_shared_allowance_repay_their_loan_on_any_flush() {
        let ac = AdmissionControl::new(
            ShedConfig {
                max_in_flight: 1,
                max_queued: 0,
            },
            Arc::new(ProxyMetrics::new()),
        );
        let first = ac.admit("a", || true).await.unwrap();
        drop(first.dispatch);
        let second = ac.admit("a", || true).await.unwrap();
        drop(second.dispatch);
        drop(first.delivery);
        assert!(ac.admit("a", || false).await.is_none());
        let _peer = ac.admit("b", || false).await.unwrap();
        drop(second.delivery);
    }

    #[tokio::test]
    async fn application_waiters_leave_room_for_another_application_and_cancel_cleanly() {
        let ac = AdmissionControl::new(
            ShedConfig {
                max_in_flight: 2,
                max_queued: 2,
            },
            Arc::new(ProxyMetrics::new()),
        );
        let first = ac.admit("a", || false).await.unwrap();
        let mut queued = Box::pin(ac.admit("a", || false));
        assert!(futures::poll!(&mut queued).is_pending());
        assert!(ac.admit("a", || false).await.is_none());
        let second = ac.admit("b", || false).await.unwrap();
        let mut other = Box::pin(ac.admit("c", || false));
        assert!(futures::poll!(&mut other).is_pending());
        assert!(ac.admit("d", || false).await.is_none());
        drop(queued);
        let mut replacement = Box::pin(ac.admit("a", || false));
        assert!(futures::poll!(&mut replacement).is_pending());
        drop(second);
        let _third = other.await.unwrap();
        drop(first);
        assert!(replacement.await.is_some());
    }
}
