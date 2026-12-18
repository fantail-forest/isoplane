#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use super::WakeItem;
#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::ExecutionMetrics;
use crate::execution_engine::{
    instances, operations,
    state::{self, scope::ReadySignal},
};

/// Routes completions onto the exec pool. Weak references, so a discarded
/// instance's late completion is a no-op rather than a resurrection.
pub(in crate::execution_engine) struct ScheduleNotification {
    queue: Weak<super::ReadyQueue>,
    index: Weak<instances::Residents>,
    operations: operations::OperationReadiness,
    #[cfg(any(test, feature = "test-util"))]
    metrics: Arc<ExecutionMetrics>,
}

use super::super::state::ScheduleResult;

impl ScheduleNotification {
    pub(in crate::execution_engine) fn for_host(
        queue: &Arc<super::ReadyQueue>,
        index: &Arc<instances::Residents>,
        operations: operations::OperationReadiness,
        #[cfg(any(test, feature = "test-util"))] metrics: Arc<ExecutionMetrics>,
    ) -> Arc<dyn ReadySignal> {
        Arc::new(Self {
            queue: Arc::downgrade(queue),
            index: Arc::downgrade(index),
            operations,
            #[cfg(any(test, feature = "test-util"))]
            metrics,
        })
    }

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
            } => self.operations.deliverable(instance, id, ticket),
            state::ReadyWork::Dispatch { dispatch, .. } => slot.ctx.dispatch(dispatch).is_some(),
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
