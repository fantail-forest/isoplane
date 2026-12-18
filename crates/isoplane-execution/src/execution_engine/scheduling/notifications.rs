use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};

#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::ExecutionMetrics;
use crate::execution_engine::instances::resident::ResidentInstance;
use crate::execution_engine::{
    instances, operations,
    state::{self, scope::ReadySignal},
};

/// Per-resident scheduler state. Queue membership is independent from
/// turn order. Neither readiness nor fairness spends background credit.
#[derive(Default)]
pub(in crate::execution_engine) struct WakeState {
    reserved: AtomicBool,
    background_last: AtomicBool,
}

impl WakeState {
    pub(super) fn prefer_background(&self, request_ready: bool) -> bool {
        !request_ready || !self.background_last.load(Ordering::Relaxed)
    }

    pub(super) fn selected(&self, scope: operations::Selection) {
        self.background_last.store(
            scope == operations::Selection::Background,
            Ordering::Relaxed,
        );
    }
}

/// Retain one place for queued, deferred or waiting work. Dropping the
/// reservation allows a later notification to request a fresh visit.
pub(in crate::execution_engine) struct WakeReservation {
    pub(super) slot: Arc<ResidentInstance>,
}

impl WakeReservation {
    pub(super) fn reserve(slot: &Arc<ResidentInstance>) -> Option<Self> {
        slot.wakes()
            .reserved
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self { slot: slot.clone() })
    }
}

impl Drop for WakeReservation {
    fn drop(&mut self) {
        self.slot.wakes().reserved.store(false, Ordering::Release);
    }
}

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
            state::ReadyWork::Dispatch { dispatch, .. } => {
                slot.scopes().dispatch(dispatch).is_some()
            }
            state::ReadyWork::Background(_) => !slot.idle_expired(),
        };
        if current {
            queue.push_wake(&slot)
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
