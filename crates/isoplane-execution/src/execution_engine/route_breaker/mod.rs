//! Per-revision protection for raw request paths. Only hard kills count.
//! A caller consumes its route ticket at terminal settlement. Dropping a
//! refused or neutral ticket just frees any probe it was holding.
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use isoplane_contracts::identity::Revision;

/// The key a breaker cools per. Version is part of `Revision`, so a deploy
/// produces a key that has never tripped.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BreakerKey {
    pub module: Revision,
    pub route: String,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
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

/// Ordinary requests share a generation until protection opens. Visits
/// admitted before the first kill are untracked, so arbitrary successful
/// requests never allocate entries.
struct Entry {
    generation: Arc<()>,
    accepts_untracked: bool,
    kills: u32,
    first_kill_ms: u64,
    open_until_ms: Option<u64>,
    probe: Weak<()>,
}

impl Entry {
    fn first_window() -> Self {
        Self {
            generation: Arc::new(()),
            accepts_untracked: true,
            kills: 0,
            first_kill_ms: 0,
            open_until_ms: None,
            probe: Weak::new(),
        }
    }

    fn admit(&mut self, now_ms: u64) -> Result<Visit, BreakerRejection> {
        match self.open_until_ms {
            None => Ok(Visit::Ordinary(Arc::downgrade(&self.generation))),
            Some(until) if now_ms < until || self.probe.strong_count() != 0 => {
                Err(BreakerRejection::Open)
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
            Visit::Untracked => self.accepts_untracked,
            Visit::Ordinary(generation) => generation.ptr_eq(&Arc::downgrade(&self.generation)),
            Visit::Probe(probe) => self.probe.ptr_eq(&Arc::downgrade(probe)),
        }
    }

    fn apply(&mut self, feedback: Feedback, now_ms: u64, cfg: &RouteBreakerConfig) {
        match feedback {
            Feedback::Neutral => (),
            Feedback::Completed => {
                self.kills = 0;
                if self.open_until_ms.take().is_some() {
                    self.probe = Weak::new();
                }
            }
            Feedback::Killed => {
                if self.kills == 0 || now_ms.saturating_sub(self.first_kill_ms) > cfg.window_ms {
                    self.kills = 1;
                    self.first_kill_ms = now_ms;
                } else {
                    self.kills = self.kills.saturating_add(1);
                }
                if self.open_until_ms.is_some() || self.kills >= cfg.kill_threshold {
                    self.open_until_ms = Some(now_ms.saturating_add(cfg.cooldown_ms));
                    self.generation = Arc::new(());
                    self.accepts_untracked = false;
                    self.probe = Weak::new();
                }
            }
        }
    }
}

enum Visit {
    Untracked,
    Ordinary(Weak<()>),
    Probe(Arc<()>),
}

/// Settlement decides this independently of delivery and HTTP status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Feedback {
    #[default]
    Neutral,
    Completed,
    Killed,
}

pub(super) struct RouteTicket {
    key: BreakerKey,
    visit: Visit,
    breaker: RouteBreaker,
}

impl RouteTicket {
    pub(super) fn settle(self, feedback: Feedback, now_ms: u64) {
        if feedback == Feedback::Neutral {
            return;
        }
        let mut entries = self.breaker.entries.lock();
        if let Some(entry) = entries.get_mut(&self.key) {
            if entry.owns(&self.visit) {
                entry.apply(feedback, now_ms, &self.breaker.cfg);
            }
            return;
        }
        if feedback != Feedback::Killed || !matches!(self.visit, Visit::Untracked) {
            return;
        }

        // Another path may have claimed the final place after admission.
        // Never evict live protection or change the invocation's outcome.
        if !self.breaker.make_room(&mut entries, now_ms) {
            drop(entries);
            tracing::warn!(app = %self.key.module.app, version = %self.key.module.version,
                max_entries = self.breaker.cfg.max_entries.get(), "route protection full, untracked kill ignored");
            return;
        }
        let mut entry = Entry::first_window();
        entry.apply(feedback, now_ms, &self.breaker.cfg);
        entries.insert(self.key, entry);
    }
}

/// Why a new invocation cannot try this route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BreakerRejection {
    /// The path is cooling down or has an outstanding probe.
    Open,
    /// Recent kills occupy all retained path entries.
    Capacity,
}

/// The table contains only routes with recent kill history or an active probe.
#[derive(Clone)]
pub(super) struct RouteBreaker {
    cfg: RouteBreakerConfig,
    entries: Arc<Mutex<HashMap<BreakerKey, Entry>>>,
}

impl RouteBreaker {
    pub(super) fn new(cfg: RouteBreakerConfig) -> Self {
        Self {
            cfg,
            entries: Arc::default(),
        }
    }

    pub(super) fn check(
        &self,
        key: &BreakerKey,
        now_ms: u64,
    ) -> Result<RouteTicket, BreakerRejection> {
        let mut entries = self.entries.lock();
        let visit = if let Some(entry) = entries.get_mut(key) {
            entry.admit(now_ms)?
        } else if self.make_room(&mut entries, now_ms) {
            Visit::Untracked
        } else {
            return Err(BreakerRejection::Capacity);
        };
        Ok(RouteTicket {
            key: key.clone(),
            visit,
            breaker: self.clone(),
        })
    }

    fn make_room(&self, entries: &mut HashMap<BreakerKey, Entry>, now_ms: u64) -> bool {
        let limit = self.cfg.max_entries.get();
        if entries.len() < limit {
            return true;
        }
        entries.retain(|_, entry| {
            entry.probe.strong_count() != 0
                || entry.open_until_ms.is_some_and(|until| until > now_ms)
                || (entry.kills > 0
                    && now_ms.saturating_sub(entry.first_kill_ms) <= self.cfg.window_ms)
        });
        entries.len() < limit
    }
}

#[cfg(test)]
mod tests;
