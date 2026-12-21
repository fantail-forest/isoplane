use std::sync::{Arc, Weak};

#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::{Count, ExecutionMetrics};
use crate::execution_engine::{
    instances,
    state::{self, scope::ReadySignal},
};

/// Routes completions onto the exec pool. Weak references, so a discarded
/// instance's late completion is a no-op rather than a resurrection.
pub(super) struct ScheduleNotification {
    queue: Weak<super::ReadyQueue>,
    lookup: instances::ResidentLookup,
    #[cfg(any(test, feature = "test-util"))]
    metrics: Arc<ExecutionMetrics>,
}

use super::super::state::ScheduleResult;

impl ScheduleNotification {
    pub(super) fn for_host(
        queue: &Arc<super::ReadyQueue>,
        lookup: instances::ResidentLookup,
        #[cfg(any(test, feature = "test-util"))] metrics: Arc<ExecutionMetrics>,
    ) -> Arc<dyn ReadySignal> {
        Arc::new(Self {
            queue: Arc::downgrade(queue),
            lookup,
            #[cfg(any(test, feature = "test-util"))]
            metrics,
        })
    }

    fn enqueue(&self, work: state::ReadyWork) -> ScheduleResult {
        // Closure takes priority over a stale registration. Instance IDs
        // are unique, and only the owner index can supply a reservation.
        let Some(queue) = self.queue.upgrade() else {
            return ScheduleResult::Stopped;
        };
        if queue.is_closed() {
            return ScheduleResult::Stopped;
        }
        let Some(handle) = self.lookup.locate(&work) else {
            return ScheduleResult::Stale;
        };
        if let state::ReadyWork::Operation(notice) = work {
            if !notice.deliverable() {
                return ScheduleResult::Stale;
            }
        }
        queue.push_wake(&handle)
    }
}

impl ReadySignal for ScheduleNotification {
    fn wake(&self, work: state::ReadyWork) -> ScheduleResult {
        let owner = work.instance();
        let result = self.enqueue(work);
        match result {
            ScheduleResult::Queued | ScheduleResult::Coalesced => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.count(Count::Wake);
            }
            ScheduleResult::Stale | ScheduleResult::Stopped => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.count(Count::DroppedWake);
                tracing::debug!(instance=%owner,"completion owner has left the scheduler");
            }
        }
        result
    }
}
