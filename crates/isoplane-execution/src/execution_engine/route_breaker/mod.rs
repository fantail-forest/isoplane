//! Per-revision protection for raw request paths. Only hard kills count.
//! A caller consumes its route ticket at terminal settlement. Dropping a
//! refused or neutral ticket just frees any probe it was holding.
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use isoplane_contracts::{dispatch::Refusal, identity::Revision};

/// All hosts of a revision share protection for the exact raw path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct RouteKeyId {
    revision: Revision,
    raw_path: String,
}

impl RouteKeyId {
    pub(super) fn new(revision: Revision, raw_path: String) -> Self {
        Self { revision, raw_path }
    }
}

/// Limit repeated hard stops on one revision and raw request path.
#[derive(Debug, Clone, Copy)]
pub struct RouteBreakerConfig {
    /// Maximum retained raw-path entries per executor; positive. Untracked paths are refused at capacity.
    pub max_entries: NonZeroUsize,
    /// Consecutive budget or cancellation-grace kills before the breaker opens.
    pub kill_threshold: u32,
    /// Window over which kills count as consecutive.
    pub window_ms: u64,
    /// How long the breaker stays open before a probe is allowed through.
    pub cooldown_ms: u64,
}

impl Default for RouteBreakerConfig {
    fn default() -> Self {
        Self {
            max_entries: NonZeroUsize::new(1024).expect("1024 is positive"),
            kill_threshold: 3,
            window_ms: 10_000,
            cooldown_ms: 5_000,
        }
    }
}

/// A retained failure window only exists after the first kill.
struct Entry {
    generation: Arc<()>,
    kills: u32,
    first_kill_ms: u64,
    open_until_ms: Option<u64>,
    probe: Weak<()>,
}

impl Entry {
    fn first_window(generation: Arc<()>) -> Self {
        Self {
            generation,
            kills: 0,
            first_kill_ms: 0,
            open_until_ms: None,
            probe: Weak::new(),
        }
    }

    fn admit(&mut self, now_ms: u64) -> Result<Visit, Refusal> {
        match self.open_until_ms {
            None => Ok(Visit::Ordinary(Arc::downgrade(&self.generation))),
            Some(until) if now_ms < until || self.probe.strong_count() != 0 => {
                Err(Refusal::BreakerOpen)
            }
            Some(_) => {
                let probe = Arc::new(());
                self.probe = Arc::downgrade(&probe);
                Ok(Visit::Probe(probe))
            }
        }
    }

    fn owns(&self, visit: &Visit) -> bool {
        match visit {
            Visit::Ordinary(generation) => generation.ptr_eq(&Arc::downgrade(&self.generation)),
            Visit::Probe(probe) => self.probe.ptr_eq(&Arc::downgrade(probe)),
        }
    }

    fn apply(&mut self, feedback: RouteOutcome, now_ms: u64, cfg: &RouteBreakerConfig) {
        match feedback {
            RouteOutcome::Neutral => (),
            RouteOutcome::Completed => {
                self.kills = 0;
                if self.open_until_ms.take().is_some() {
                    self.probe = Weak::new();
                }
            }
            RouteOutcome::Killed => {
                if self.kills == 0 || now_ms.saturating_sub(self.first_kill_ms) > cfg.window_ms {
                    self.kills = 1;
                    self.first_kill_ms = now_ms;
                } else {
                    self.kills = self.kills.saturating_add(1);
                }
                if self.open_until_ms.is_some() || self.kills >= cfg.kill_threshold {
                    self.open_until_ms = Some(now_ms.saturating_add(cfg.cooldown_ms));
                    self.generation = Arc::new(());
                    self.probe = Weak::new();
                }
            }
        }
    }
}

enum Visit {
    Ordinary(Weak<()>),
    Probe(Arc<()>),
}

/// Settlement decides this independently of delivery and HTTP status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RouteOutcome {
    #[default]
    Neutral,
    Completed,
    Killed,
}

/// The ticket carries its issuing breaker. Neither the path nor the
/// generation can be supplied again by the consumer.
pub(super) struct RouteTicket {
    breaker: Arc<RouteBreaker>,
    key: Arc<RouteKeyId>,
    visit: Option<Visit>,
}

impl RouteTicket {
    pub(super) fn record(self, result: RouteOutcome) {
        self.record_at(result, super::accounting::wall_millis());
    }

    fn record_at(mut self, result: RouteOutcome, now_ms: u64) {
        if let Some(visit) = self.visit.take() {
            self.breaker.record(&self.key, visit, result, now_ms);
        }
    }
}

impl Drop for RouteTicket {
    fn drop(&mut self) {
        if let Some(visit) = self.visit.take() {
            self.breaker
                .record(&self.key, visit, RouteOutcome::Neutral, 0);
        }
    }
}

#[derive(Default)]
struct Routes {
    protected: HashMap<Arc<RouteKeyId>, Entry>,
    // A group lasts only as long as its outstanding tickets, or until
    // the first kill moves its generation into the bounded history.
    // It reserves no history capacity.
    pending: HashMap<Arc<RouteKeyId>, Arc<()>>,
}

impl Routes {
    fn make_room(&mut self, cfg: &RouteBreakerConfig, now_ms: u64) -> bool {
        let limit = cfg.max_entries.get();
        if self.protected.len() < limit {
            return true;
        }
        self.protected.retain(|_, entry| {
            entry.probe.strong_count() != 0
                || entry.open_until_ms.is_some_and(|until| until > now_ms)
                || (entry.kills > 0 && now_ms.saturating_sub(entry.first_kill_ms) <= cfg.window_ms)
        });
        self.protected.len() < limit
    }
}

pub(super) struct RouteBreaker {
    cfg: RouteBreakerConfig,
    routes: Mutex<Routes>,
}

impl RouteBreaker {
    pub(super) fn new(cfg: RouteBreakerConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            routes: Mutex::default(),
        })
    }

    pub(super) fn check(self: &Arc<Self>, key: RouteKeyId) -> Result<RouteTicket, Refusal> {
        self.issue(key, super::accounting::wall_millis())
    }

    #[cfg(test)]
    pub(super) fn record_kills(self: &Arc<Self>, key: &RouteKeyId, count: u64) {
        for now in 0..count {
            self.check_at(key, now)
                .unwrap()
                .record_at(RouteOutcome::Killed, now);
        }
    }

    #[cfg(test)]
    pub(super) fn check_at(
        self: &Arc<Self>,
        key: &RouteKeyId,
        now_ms: u64,
    ) -> Result<RouteTicket, Refusal> {
        self.issue(key.clone(), now_ms)
    }

    fn issue(self: &Arc<Self>, key: RouteKeyId, now_ms: u64) -> Result<RouteTicket, Refusal> {
        let mut routes = self.routes.lock();
        let key = Arc::new(key);
        let visit = if let Some(entry) = routes.protected.get_mut(&key) {
            entry.admit(now_ms)?
        } else if routes.make_room(&self.cfg, now_ms) {
            let generation = routes.pending.entry(key.clone()).or_default();
            Visit::Ordinary(Arc::downgrade(generation))
        } else {
            return Err(Refusal::BreakerCapacity);
        };
        Ok(RouteTicket {
            breaker: self.clone(),
            key,
            visit: Some(visit),
        })
    }

    fn record(&self, key: &Arc<RouteKeyId>, visit: Visit, result: RouteOutcome, now_ms: u64) {
        let mut routes = self.routes.lock();
        if let Some(entry) = routes.protected.get_mut(key) {
            if entry.owns(&visit) {
                entry.apply(result, now_ms, &self.cfg);
            }
            return;
        }
        let Visit::Ordinary(generation) = visit else {
            return;
        };
        if !routes
            .pending
            .get(key)
            .is_some_and(|current| std::ptr::eq(generation.as_ptr(), Arc::as_ptr(current)))
        {
            return;
        }
        // All issues and returns of pending tickets pass this lock.
        // A retired generation can never be mistaken for a fresh one.
        drop(generation);
        let killed = result == RouteOutcome::Killed;
        if killed && routes.make_room(&self.cfg, now_ms) {
            let generation = routes
                .pending
                .remove(key)
                .expect("checked pending generation");
            let mut entry = Entry::first_window(generation);
            entry.apply(result, now_ms, &self.cfg);
            routes.protected.insert(key.clone(), entry);
            return;
        }
        if routes
            .pending
            .get(key)
            .is_some_and(|generation| Arc::weak_count(generation) == 0)
        {
            routes.pending.remove(key);
        }
        if killed {
            drop(routes);
            tracing::warn!(app = %key.revision.app, version = %key.revision.version,
                max_entries = self.cfg.max_entries.get(), "route protection full, untracked kill ignored");
        }
    }
}

#[cfg(test)]
mod tests;
