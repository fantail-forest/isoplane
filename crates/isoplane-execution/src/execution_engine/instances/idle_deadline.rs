use crate::execution_engine::*;
use isoplane_sandbox::wasm_sandbox::resources::IdleTimers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleStep {
    Wake {
        at: tokio::time::Instant,
        stop_at: tokio::time::Instant,
    },
    Stop {
        at: tokio::time::Instant,
    },
}

impl IdleStep {
    fn after(timers: IdleTimers, stop_at: tokio::time::Instant) -> Self {
        match timers.earliest_deadline {
            Some(at) if at < stop_at => Self::Wake { at, stop_at },
            Some(_) | None => Self::Stop { at: stop_at },
        }
    }
}

/// Only requests renew an idle window. A watcher can be superseded by
/// a background turn without moving the absolute stop time.
#[derive(Default)]
pub(in crate::execution_engine) struct IdleDeadline(Mutex<Option<Window>>);

struct Window {
    stop_at: tokio::time::Instant,
    watch: Option<Watch>,
}

struct Watch {
    generation: Arc<()>,
    task: tokio::task::AbortHandle,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl IdleDeadline {
    pub(in crate::execution_engine) fn begin(&self, stop_at: tokio::time::Instant) {
        *self.0.lock() = Some(Window {
            stop_at,
            watch: None,
        });
    }

    pub(in crate::execution_engine) fn cancel(&self) {
        self.0.lock().take();
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn stop_at(&self) -> Option<tokio::time::Instant> {
        self.0.lock().as_ref().map(|window| window.stop_at)
    }

    pub(in crate::execution_engine) fn expired(&self, now: tokio::time::Instant) -> bool {
        self.0
            .lock()
            .as_ref()
            .is_some_and(|window| now >= window.stop_at)
    }

    /// Called under the same guard as the new request. A waiting callback
    /// must lose its authority before the guest becomes active.
    pub(in crate::execution_engine) fn admit(&self, now: tokio::time::Instant) -> bool {
        let mut current = self.0.lock();
        if current.as_ref().is_some_and(|window| now >= window.stop_at) {
            return false;
        }
        current.take();
        true
    }

    fn current(&self, generation: &Arc<()>) -> bool {
        self.0
            .lock()
            .as_ref()
            .and_then(|w| w.watch.as_ref())
            .is_some_and(|watch| Arc::ptr_eq(&watch.generation, generation))
    }
}

impl ExecutionEngine {
    /// Install exactly one watcher. Its stop is independent of the presence
    /// of timers, retained operations, refill debt and background activity.
    pub(in crate::execution_engine) fn watch_idle_timers(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) {
        let has_host_work = slot.ctx.background.has_work()
            || self.rt.futures.pending_total(slot.id) > 0
            || self.rt.futures.has_background_ready(slot.id);
        #[cfg(feature = "rust-guests")]
        let has_host_work = has_host_work || slot.ctx.platform.has_outbound_http();
        let timers = slot.ctx.idle_timers();
        if has_host_work || timers.is_some() {
            slot.ctx.report_background();
        }
        let mut state = slot.idle.0.lock();
        let window = state.get_or_insert_with(|| Window {
            // A cancelled first start can return a freshly restored store.
            stop_at: slot.ctx.background.now()
                + Duration::from_millis(self.cfg.background_idle_limit_ms),
            watch: None,
        });
        let stop_at = window.stop_at;
        let step = IdleStep::after(
            timers.unwrap_or(IdleTimers {
                earliest_deadline: None,
            }),
            stop_at,
        );
        let executor = Arc::downgrade(self);
        let watched = Arc::downgrade(slot);
        let entry = Arc::downgrade(entry);
        let generation = Arc::new(());
        let check = generation.clone();
        let task = self.cleanup.spawn_on(
            async move {
                if let IdleStep::Wake { at, .. } = step {
                    tokio::time::sleep_until(at).await;
                    let (Some(executor), Some(slot)) = (executor.upgrade(), watched.upgrade())
                    else {
                        return;
                    };
                    let due = {
                        let current = slot.idle.0.lock();
                        if !current
                            .as_ref()
                            .and_then(|w| w.watch.as_ref())
                            .is_some_and(|watch| Arc::ptr_eq(&watch.generation, &check))
                        {
                            return;
                        }
                        let due = slot.ctx.background.now() < stop_at;
                        if due {
                            slot.ctx.background.requested.store(true, Ordering::Release);
                        }
                        due
                    };
                    if due {
                        executor.schedule_remaining(&slot);
                    }
                }
                tokio::time::sleep_until(stop_at).await;
                let (Some(executor), Some(slot), Some(entry)) =
                    (executor.upgrade(), watched.upgrade(), entry.upgrade())
                else {
                    return;
                };
                let reactor = executor.rt.reactor.clone();
                let cleanup = executor.cleanup.token();
                reactor.spawn_blocking(move || {
                    let _cleanup = cleanup;
                    executor.expire_idle(&entry, &slot, &check);
                });
            },
            &self.rt.reactor,
        );
        window.watch = Some(Watch {
            generation,
            task: task.abort_handle(),
        });
    }

    fn expire_idle(
        &self,
        entry: &Arc<Registration>,
        slot: &Arc<ResidentInstance>,
        generation: &Arc<()>,
    ) {
        let _execution = slot.lock_execution();
        if !slot.idle.current(generation) || !slot.idle.expired(slot.ctx.background.now()) {
            return;
        }
        let shared = entry.placement.shared.lock();
        let Some(idle) = entry
            .placement
            .pool
            .take_idle(slot.id, |slot| slot.state() == LifecycleTier::Parked)
        else {
            // A pending reservation was removed from the idle list. Its
            // owner must revalidate the deadline at entry.
            return;
        };
        drop(shared);
        self.stop_idle(entry, idle);
    }
    pub(in crate::execution_engine) fn stop_idle(
        &self,
        entry: &Arc<Registration>,
        slot: Arc<ResidentInstance>,
    ) {
        let module = entry.lease.image.module();
        tracing::info!(target: "isoplane_execution::execution_engine::transition",
            event = "instance_transition", tenant = %entry.lease.owner,
            app = %module.app, version = %module.version,
            instance = slot.id.0, previous = slot.state().as_str(), current = "discarded",
            cause = "no_request_for_background");
        self.rt.futures.release_instance(slot.id);
        self.instances.forget(&slot);
        slot.discard();
    }
}

#[cfg(test)]
mod tests;
