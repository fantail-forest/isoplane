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
    pub(super) fn wake(&self, owner: InstanceId) -> ScheduleResult {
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
        match slot {
            Some(slot) if slot.state().is_resident() => queue.push_wake(WakeItem { slot }),
            _ => ScheduleResult::Stale,
        }
    }
}

impl ReadySignal for ScheduleNotification {
    fn signal(&self, owner: InstanceId) {
        match self.wake(owner) {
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
    }
}
