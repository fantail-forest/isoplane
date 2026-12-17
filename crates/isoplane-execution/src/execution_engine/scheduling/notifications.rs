use crate::execution_engine::*;

/// Routes completions onto the exec pool. Weak references, so a discarded
/// instance's late completion is a no-op rather than a resurrection.
pub(in crate::execution_engine) struct ScheduleNotification {
    pub(in crate::execution_engine) queue: Weak<super::ReadyQueue>,
    pub(in crate::execution_engine) index: Weak<instances::Residents>,
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) metrics: Arc<ExecutionMetrics>,
}

use super::super::state::ScheduleResult;

impl ScheduleNotification {
    fn enqueue(&self, work: state::ReadyWork) -> ScheduleResult {
        let owner = work.instance();
        // Closure takes priority over a stale registration. Instance IDs
        // are unique, and only the owner index can supply a reservation.
        let Some(queue) = self.queue.upgrade() else {
            return ScheduleResult::Stopped;
        };
        if queue.state.lock().closed {
            return ScheduleResult::Stopped;
        }
        let slot = self
            .index
            .upgrade()
            .and_then(|residents| residents.locate(owner));
        let Some(slot) = slot.filter(|slot| slot.state().is_resident()) else {
            return ScheduleResult::Stale;
        };
        let current = match work {
            state::ReadyWork::Operation {
                instance,
                id,
                ticket,
            } => slot
                .ctx
                .rt
                .as_ref()
                .is_some_and(|runtime| runtime.futures.deliverable(instance, id, ticket)),
            state::ReadyWork::Grace { dispatch, .. } => slot.ctx.dispatch(dispatch).is_some(),
            state::ReadyWork::Background(_) => !slot.idle.expired(slot.ctx.background.now()),
        };
        if current {
            queue.push_wake(WakeItem { slot })
        } else {
            ScheduleResult::Stale
        }
    }
}

impl ReadySignal for ScheduleNotification {
    fn wake(&self, work: state::ReadyWork) -> ScheduleResult {
        let owner = work.instance();
        let result = self.enqueue(work);
        match result {
            ScheduleResult::Queued | ScheduleResult::Coalesced => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.wakes.fetch_add(1, Ordering::Relaxed);
            }
            ScheduleResult::Stale | ScheduleResult::Stopped => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.wakes_dropped.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(instance=%owner,"completion owner has left the scheduler");
            }
        }
        result
    }
}
