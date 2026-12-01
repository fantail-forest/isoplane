use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::metrics::ProxyMetrics;

/// Node-wide request budgets. Each application can use half of each budget, rounded up.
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

/// Joint node and application admission for routed requests.
pub struct AdmissionControl {
    node: Budget,
    apps: Mutex<HashMap<String, Arc<Budget>>>,
    cfg: ShedConfig,
    metrics: Arc<ProxyMetrics>,
}

pub(crate) struct Admission {
    pub(crate) dispatch: Permits,
    pub(crate) delivery: Permits,
}

pub(crate) struct Permits {
    _app: OwnedSemaphorePermit,
    _node: OwnedSemaphorePermit,
    _budget: Arc<Budget>,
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

    fn application(&self, app: &str) -> Arc<Budget> {
        let mut apps = self.apps.lock();
        if let Some(budget) = apps.get(app) {
            return budget.clone();
        }
        if apps.len() == apps.capacity() {
            apps.retain(|_, entry| Arc::strong_count(entry) > 1);
        }
        let budget = Arc::new(Budget::new(
            self.cfg.max_in_flight.div_ceil(2),
            self.cfg.max_queued.div_ceil(2),
            self.cfg.max_in_flight,
        ));
        apps.insert(app.to_owned(), budget.clone());
        budget
    }

    async fn reserve(&self, app: &str) -> Option<Admission> {
        let budget = self.application(app);
        let fast = || {
            Some((
                budget.dispatch.clone().try_acquire_owned().ok()?,
                self.node.dispatch.clone().try_acquire_owned().ok()?,
            ))
        };
        let (app_dispatch, node_dispatch) = match fast() {
            Some(slots) => slots,
            None => {
                let _app_queue = budget.queue.try_acquire().ok()?;
                let _node_queue = self.node.queue.try_acquire().ok()?;
                let started = Instant::now();
                let app = budget.dispatch.clone().acquire_owned().await.ok()?;
                let node = self.node.dispatch.clone().acquire_owned().await.ok()?;
                self.metrics.admission_wait.record(started.elapsed());
                (app, node)
            }
        };
        Some(Admission {
            delivery: Permits {
                _app: budget.delivery.clone().try_acquire_owned().ok()?,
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

    pub(crate) async fn admit(&self, app: &str) -> Option<Admission> {
        let admission = self.reserve(app).await;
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
    async fn application_waiters_leave_room_for_another_application_and_cancel_cleanly() {
        let ac = AdmissionControl::new(
            ShedConfig {
                max_in_flight: 2,
                max_queued: 2,
            },
            Arc::new(ProxyMetrics::new()),
        );
        let first = ac.admit("a").await.unwrap();
        let mut queued = Box::pin(ac.admit("a"));
        assert!(futures::poll!(&mut queued).is_pending());
        assert!(ac.admit("a").await.is_none());
        let second = ac.admit("b").await.unwrap();
        let mut other = Box::pin(ac.admit("c"));
        assert!(futures::poll!(&mut other).is_pending());
        assert!(ac.admit("d").await.is_none());
        drop(queued);
        let mut replacement = Box::pin(ac.admit("a"));
        assert!(futures::poll!(&mut replacement).is_pending());
        drop(second);
        let _third = other.await.unwrap();
        drop(first);
        assert!(replacement.await.is_some());
    }
}
