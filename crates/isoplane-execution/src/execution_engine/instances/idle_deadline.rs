use std::{sync::Arc, time::Duration};

use parking_lot::Mutex;
use tokio::{task::AbortHandle, time::Instant};

use super::{resident::ResidentInstance, InstanceManager};
use crate::execution_engine::{lifecycle::Registration, state::tasks::ReactorClock};

/// Only requests renew an idle window. A watcher can be superseded by
/// a background turn without moving the absolute stop time.
#[cfg_attr(any(test, feature = "test-util"), derive(Default))]
pub(in crate::execution_engine) struct IdleDeadline {
    clock: ReactorClock,
    window: Mutex<Option<Window>>,
}

struct Window {
    stop_at: Instant,
    watch: Option<Watch>,
}

/// The identity of this particular return to the pool. Successive returns
/// may have the same stop time but different pending callbacks.
pub(in crate::execution_engine) struct IdleWindow(Instant);

impl IdleWindow {
    pub(in crate::execution_engine) fn deadline(&self) -> Instant {
        self.0
    }
}

struct Watch {
    generation: Arc<IdleWindow>,
    expiry: AbortHandle,
    callback: Option<AbortHandle>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.expiry.abort();
        if let Some(callback) = &self.callback {
            callback.abort();
        }
    }
}

impl IdleDeadline {
    pub(super) fn new(clock: ReactorClock) -> Self {
        Self {
            clock,
            window: Mutex::default(),
        }
    }

    pub(in crate::execution_engine) fn now(&self) -> Instant {
        self.clock.now()
    }

    /// The last request ends a period of active use. A cancelled first
    /// start can also leave a new store idle. All subsequent returns to the
    /// pool keep this cutoff until a request is actually admitted.
    fn arm(&self, limit: Duration) {
        self.window.lock().get_or_insert_with(|| Window {
            stop_at: self.now() + limit,
            watch: None,
        });
    }

    /// Stop callbacks without reopening an expired poll account during
    /// teardown. Only admission can clear the deadline.
    pub(super) fn stop_watching(&self) {
        if let Some(window) = self.window.lock().as_mut() {
            window.watch.take();
        }
    }

    pub(super) fn has_window(&self) -> bool {
        self.window.lock().is_some()
    }

    #[cfg(test)]
    pub(super) fn stop_at(&self) -> Option<Instant> {
        self.window.lock().as_ref().map(|window| window.stop_at)
    }

    /// Sample under the guard so a delayed poll cannot use a pre-lock time
    /// for either its eligibility check or its credit.
    pub(in crate::execution_engine) fn live_time(&self) -> Option<Instant> {
        self.sample(self.window.lock().as_ref())
    }

    fn sample(&self, window: Option<&Window>) -> Option<Instant> {
        let now = self.now();
        window.is_none_or(|w| now < w.stop_at).then_some(now)
    }

    /// Called under the same guard as the new request. A waiting callback
    /// must lose its authority before the guest becomes active.
    pub(super) fn admit(&self) -> bool {
        let mut current = self.window.lock();
        if self.sample(current.as_ref()).is_none() {
            return false;
        }
        current.take();
        true
    }

    fn watch(
        &self,
        expire: impl FnOnce(Arc<IdleWindow>) -> AbortHandle,
        callback: impl FnOnce(Arc<IdleWindow>) -> Option<AbortHandle>,
    ) {
        let mut current = self.window.lock();
        let Some(window) = current.as_mut() else {
            // A new admission or discard already invalidated this window.
            return;
        };
        let generation = Arc::new(IdleWindow(window.stop_at));
        window.watch = Some(Watch {
            expiry: expire(generation.clone()),
            callback: callback(generation.clone()),
            generation,
        });
    }

    /// Record only demand under the guard. Notification happens after
    /// returning, and a late or superseded callback cannot take a turn.
    pub(in crate::execution_engine) fn claim_callback(
        &self,
        generation: &Arc<IdleWindow>,
        claim: impl FnOnce(),
    ) -> bool {
        self.if_current(generation, |now| {
            if now >= generation.deadline() {
                return false;
            }
            claim();
            true
        })
    }

    fn if_current(
        &self,
        generation: &Arc<IdleWindow>,
        check: impl FnOnce(Instant) -> bool,
    ) -> bool {
        self.window
            .lock()
            .as_ref()
            .and_then(|w| w.watch.as_ref())
            .is_some_and(|watch| Arc::ptr_eq(&watch.generation, generation) && check(self.now()))
    }
}

impl InstanceManager {
    pub(super) fn arm_idle(&self, slot: &ResidentInstance) {
        slot.idle.arm(self.policy.idle_limit);
    }

    /// Always arm the stop, even for a resident without background work.
    /// The callback task, if any, has no role in enforcing this deadline.
    pub(super) fn watch_idle(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) {
        let timers = slot.scopes().on_idle(&self.tasks);
        slot.idle.watch(
            |window| {
                let manager = Arc::downgrade(self);
                let watched = Arc::downgrade(slot);
                let entry = Arc::downgrade(entry);
                self.tasks.spawn(async move {
                    tokio::time::sleep_until(window.deadline()).await;
                    let (Some(manager), Some(slot), Some(entry)) =
                        (manager.upgrade(), watched.upgrade(), entry.upgrade())
                    else {
                        return;
                    };
                    let tasks = manager.tasks.clone();
                    tasks.blocking(move || manager.expire_idle(&entry, &slot, &window));
                })
            },
            |window| slot.background().arm_timer(window, timers, &self.tasks),
        );
    }

    fn expire_idle(
        &self,
        entry: &Arc<Registration>,
        slot: &Arc<ResidentInstance>,
        window: &Arc<IdleWindow>,
    ) {
        let _execution = slot.lock_execution();
        if !slot.idle.if_current(window, |now| now >= window.deadline()) {
            return;
        }
        let Some(idle) = self.placement(entry).take_parked(slot.id()) else {
            // A pending reservation was removed from the idle list. Its
            // owner must revalidate the deadline at entry.
            return;
        };
        self.stop_idle(entry, idle);
    }
    pub(in crate::execution_engine) fn stop_idle(
        &self,
        entry: &Arc<Registration>,
        slot: Arc<ResidentInstance>,
    ) {
        let revision = entry.revision();
        tracing::info!(target: isoplane_contracts::observation::TRANSITION_TARGET,
            event = "instance_transition", tenant = %entry.tenant(),
            app = %revision.app, version = %revision.version,
            instance = slot.id().sequence(), previous = slot.state().as_str(), current = "discarded",
            cause = "no_request_for_background");
        self.discard(&slot);
    }
}

#[cfg(test)]
mod tests;
