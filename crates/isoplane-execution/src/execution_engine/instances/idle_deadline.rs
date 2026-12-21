use std::sync::Arc;

use parking_lot::Mutex;
use tokio::{task::AbortHandle, time::Instant};

use super::{resident::ResidentInstance, InstanceManager};
use crate::execution_engine::lifecycle::Registration;

/// Only requests renew an idle window. A watcher can be superseded by
/// a background turn without moving the absolute stop time.
#[derive(Default)]
pub(in crate::execution_engine) struct IdleDeadline(Mutex<Option<Window>>);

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
    pub(super) fn begin(&self, stop_at: Instant) {
        *self.0.lock() = Some(Window {
            stop_at,
            watch: None,
        });
    }

    /// A cancelled initial start can return a fresh store. Returning an
    /// existing idle store or running background work never extends its life.
    pub(super) fn ensure(&self, stop_at: Instant) {
        self.0.lock().get_or_insert(Window {
            stop_at,
            watch: None,
        });
    }

    /// Stop callbacks without reopening an expired poll account during
    /// teardown. Only admission can clear the deadline.
    pub(super) fn stop_watching(&self) {
        if let Some(window) = self.0.lock().as_mut() {
            window.watch.take();
        }
    }

    pub(super) fn has_window(&self) -> bool {
        self.0.lock().is_some()
    }

    #[cfg(test)]
    pub(super) fn stop_at(&self) -> Option<Instant> {
        self.0.lock().as_ref().map(|window| window.stop_at)
    }

    pub(in crate::execution_engine) fn expired(&self, now: Instant) -> bool {
        self.0
            .lock()
            .as_ref()
            .is_some_and(|window| now >= window.stop_at)
    }

    /// Called under the same guard as the new request. A waiting callback
    /// must lose its authority before the guest becomes active.
    pub(super) fn admit(&self, now: Instant) -> bool {
        let mut current = self.0.lock();
        if current.as_ref().is_some_and(|window| now >= window.stop_at) {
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
        let mut current = self.0.lock();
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

    /// Check and claim atomically with respect to admission. Only record
    /// demand under the guard. Notify the scheduler after returning.
    pub(in crate::execution_engine) fn if_current(
        &self,
        generation: &Arc<IdleWindow>,
        claim: impl FnOnce() -> bool,
    ) -> bool {
        self.0
            .lock()
            .as_ref()
            .and_then(|w| w.watch.as_ref())
            .is_some_and(|watch| Arc::ptr_eq(&watch.generation, generation) && claim())
    }
}

impl InstanceManager {
    pub(super) fn last_request_ended(&self, slot: &ResidentInstance) {
        slot.idle
            .begin(slot.background().now() + self.policy.idle_limit);
    }

    /// Always arm the stop, even for a resident without background work.
    /// The callback task, if any, has no role in enforcing this deadline.
    pub(super) fn watch_idle(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) {
        let timers = slot.scopes().retained_timers();
        slot.background().schedule(&self.tasks);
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
        if !slot
            .idle
            .if_current(window, || slot.background().now() >= window.deadline())
        {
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
            instance = slot.id().0, previous = slot.state().as_str(), current = "discarded",
            cause = "no_request_for_background");
        self.discard(&slot);
    }
}

#[cfg(test)]
mod tests;
