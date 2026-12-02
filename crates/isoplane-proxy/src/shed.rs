use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

use crate::metrics::ProxyMetrics;

/// Node-wide request budgets shared by applications with demand.
#[derive(Debug, Clone, Copy)]
pub struct ShedConfig {
    /// Concurrent guest dispatches. Up to twice this many responses may be delivering.
    pub max_in_flight: usize,
    /// Maximum number of requests waiting for dispatch admission.
    pub max_queued: usize,
}

impl Default for ShedConfig {
    fn default() -> Self {
        Self {
            max_in_flight: 256,
            max_queued: 1024,
        }
    }
}

struct Ticket {
    order: u64,
    granted: AtomicBool,
}

struct Waiter {
    ticket: Arc<Ticket>,
    notify: oneshot::Sender<()>,
}

#[derive(Default)]
struct Application {
    running: usize,
    waiting: BTreeMap<u64, Waiter>,
}

impl Application {
    fn priority(&self) -> Option<(usize, u64)> {
        self.waiting
            .first_key_value()
            .map(|(&first, _)| (self.running, first))
    }
}

#[derive(Default)]
struct Requests {
    apps: HashMap<Arc<str>, Application>,
    next: BTreeMap<(usize, u64), Arc<str>>,
    donors: BTreeMap<(usize, usize, u64), Arc<str>>,
    in_flight: usize,
    queued: usize,
    sequence: u64,
}

impl Requests {
    // Reindex only the application whose occupancy or backlog changed.
    fn update<T>(&mut self, name: &Arc<str>, change: impl FnOnce(&mut Application) -> T) -> T {
        let app = self.apps.entry(name.clone()).or_default();
        if let Some((running, first)) = app.priority() {
            self.next.remove(&(running, first));
            self.donors.remove(&(app.waiting.len(), running, first));
        }
        let result = change(app);
        if let Some((running, first)) = app.priority() {
            self.next.insert((running, first), name.clone());
            self.donors
                .insert((app.waiting.len(), running, first), name.clone());
        } else if app.running == 0 {
            self.apps.remove(name);
        }
        result
    }

    fn lend_place(&mut self, newcomer: &str) -> Option<Waiter> {
        let (held, running) = self
            .apps
            .get(newcomer)
            .map_or((0, 0), |app| (app.waiting.len(), app.running));
        let (&(depth, occupied, _), donor) = self.donors.last_key_value()?;
        if depth <= held || (depth == held + 1 && occupied <= running) {
            return None;
        }
        let name = donor.clone();
        let (_, waiter) = self.update(&name, |app| app.waiting.pop_last())?;
        self.queued -= 1;
        Some(waiter)
    }

    fn give_up_dispatch(&mut self, app: &Arc<str>) -> Option<Waiter> {
        // Include the completing request in its application's occupancy when choosing a successor.
        let next = self.next.first_key_value().map(|(_, name)| name.clone());
        self.update(app, |app| app.running -= 1);
        if let Some(next) = next {
            let waiter = self.update(&next, |app| {
                let (_, waiter) = app.waiting.pop_first()?;
                app.running += 1;
                Some(waiter)
            })?;
            self.queued -= 1;
            waiter.ticket.granted.store(true, Ordering::Release);
            Some(waiter)
        } else {
            self.in_flight -= 1;
            None
        }
    }
}

/// Node-wide HTTP dispatch and response delivery admission.
pub struct AdmissionControl {
    requests: Mutex<Requests>,
    deliveries: Arc<Semaphore>,
    cfg: ShedConfig,
    metrics: Arc<ProxyMetrics>,
}

pub(crate) struct Admission {
    pub(crate) dispatch: DispatchPermit,
    pub(crate) delivery: OwnedSemaphorePermit,
}

pub(crate) struct DispatchPermit {
    control: Arc<AdmissionControl>,
    app: Arc<str>,
    ticket: Option<Arc<Ticket>>,
}

impl Drop for DispatchPermit {
    fn drop(&mut self) {
        let mut requests = self.control.requests.lock();
        if let Some(ticket) = &self.ticket {
            if !ticket.granted.load(Ordering::Acquire) {
                if requests
                    .apps
                    .get(&self.app)
                    .is_some_and(|app| app.waiting.contains_key(&ticket.order))
                {
                    let removed =
                        requests.update(&self.app, |app| app.waiting.remove(&ticket.order));
                    requests.queued -= 1;
                    drop(requests);
                    drop(removed);
                }
                return;
            }
        }
        let next = requests.give_up_dispatch(&self.app);
        drop(requests);
        if let Some(waiter) = next {
            let _ = waiter.notify.send(());
        }
    }
}

impl AdmissionControl {
    /// Creates the dispatch and delivery budgets used by one proxy.
    pub fn new(cfg: ShedConfig, metrics: Arc<ProxyMetrics>) -> Self {
        Self {
            requests: Mutex::default(),
            deliveries: Arc::new(Semaphore::new(
                cfg.max_in_flight
                    .saturating_mul(2)
                    .min(Semaphore::MAX_PERMITS),
            )),
            cfg,
            metrics,
        }
    }

    async fn reserve(self: &Arc<Self>, app: &str) -> Option<Admission> {
        let (permit, wait, displaced) = {
            let mut requests = self.requests.lock();
            let app = requests
                .apps
                .get_key_value(app)
                .map(|(name, _)| name.clone())
                .unwrap_or_else(|| Arc::from(app));
            let permit = |ticket| DispatchPermit {
                control: self.clone(),
                app: app.clone(),
                ticket,
            };
            if requests.in_flight < self.cfg.max_in_flight {
                requests.in_flight += 1;
                requests.update(&app, |app| app.running += 1);
                (permit(None), None, None)
            } else {
                let displaced = if requests.queued == self.cfg.max_queued {
                    Some(requests.lend_place(&app)?)
                } else {
                    None
                };
                let ticket = Arc::new(Ticket {
                    order: requests.sequence,
                    granted: AtomicBool::new(false),
                });
                requests.sequence += 1;
                let (notify, wait) = oneshot::channel();
                let permit = permit(Some(ticket.clone()));
                requests.update(&app, |app| {
                    app.waiting.insert(ticket.order, Waiter { ticket, notify });
                });
                requests.queued += 1;
                (permit, Some(wait), displaced)
            }
        };
        drop(displaced);
        if let Some(wait) = wait {
            let started = Instant::now();
            wait.await.ok()?;
            self.metrics.admission_wait.record(started.elapsed());
        }
        Some(Admission {
            delivery: self.deliveries.clone().try_acquire_owned().ok()?,
            dispatch: permit,
        })
    }

    pub(crate) async fn admit(self: &Arc<Self>, app: &str) -> Option<Admission> {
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
    async fn a_busy_application_uses_the_pool_and_a_waiting_peer_gets_the_next_release() {
        let ac = Arc::new(AdmissionControl::new(
            ShedConfig {
                max_in_flight: 2,
                max_queued: 2,
            },
            Arc::new(ProxyMetrics::new()),
        ));
        let first = ac.admit("a").await.unwrap();
        let _second = ac.admit("a").await.unwrap();
        let mut queued = Box::pin(ac.admit("a"));
        let mut tail = Box::pin(ac.admit("a"));
        assert!(futures::poll!(&mut queued).is_pending());
        assert!(futures::poll!(&mut tail).is_pending());
        let mut peer = Box::pin(ac.admit("b"));
        assert!(futures::poll!(&mut peer).is_pending());
        assert!(tail.await.is_none());
        drop(first);
        let peer = peer.await.unwrap();
        assert!(futures::poll!(&mut queued).is_pending());
        drop(peer);
        assert!(queued.await.is_some());
    }

    #[tokio::test]
    async fn slow_deliveries_share_the_node_budget_and_release_capacity_on_flush() {
        let ac = Arc::new(AdmissionControl::new(
            ShedConfig {
                max_in_flight: 1,
                max_queued: 0,
            },
            Arc::new(ProxyMetrics::new()),
        ));
        let first = ac.admit("a").await.unwrap();
        drop(first.dispatch);
        let second = ac.admit("a").await.unwrap();
        drop(second.dispatch);
        assert!(ac.admit("b").await.is_none());
        drop(first.delivery);
        let _peer = ac.admit("b").await.unwrap();
        drop(second.delivery);
    }

    #[tokio::test]
    async fn cancelling_before_or_after_a_grant_returns_its_place() {
        let ac = Arc::new(AdmissionControl::new(
            ShedConfig {
                max_in_flight: 1,
                max_queued: 1,
            },
            Arc::new(ProxyMetrics::new()),
        ));
        let first = ac.admit("a").await.unwrap();
        let mut wait = Box::pin(ac.admit("b"));
        assert!(futures::poll!(&mut wait).is_pending());
        drop(wait);
        let mut replacement = Box::pin(ac.admit("c"));
        assert!(futures::poll!(&mut replacement).is_pending());
        drop(first);
        drop(replacement);
        assert!(ac.admit("d").await.is_some());
    }
}
