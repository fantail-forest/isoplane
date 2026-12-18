use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};

#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::{Count, ExecutionMetrics};
use crate::execution_engine::{
    instances, operations,
    state::{self, scope::ReadySignal},
};
use crate::execution_engine::{instances::WakeHandle, state::ExecutionLease};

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
pub(super) struct WakeReservation {
    handle: WakeHandle,
}

impl WakeReservation {
    pub(super) fn reserve(handle: &WakeHandle) -> Option<Self> {
        handle
            .wakes()
            .reserved
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self {
                handle: handle.clone(),
            })
    }

    pub(super) fn handle(&self) -> &WakeHandle {
        &self.handle
    }

    /// On contention transfer this exact reservation to the running turn.
    /// A successful claim releases the queue place before invoking the
    /// visitor, so another signal can request a follow-up turn.
    pub(super) fn visit(
        self,
        ready: &Arc<super::ReadyQueue>,
        enter: impl FnOnce(&ExecutionLease<'_>),
    ) {
        let handle = self.handle.clone();
        let queue = ready.clone();
        let Some(turn) = handle.claim_wake(move || queue.push_reserved(self)) else {
            return;
        };
        enter(&turn);
    }
}

impl Drop for WakeReservation {
    fn drop(&mut self) {
        self.handle.wakes().reserved.store(false, Ordering::Release);
    }
}

/// Routes completions onto the exec pool. Weak references, so a discarded
/// instance's late completion is a no-op rather than a resurrection.
pub(super) struct ScheduleNotification {
    queue: Weak<super::ReadyQueue>,
    lookup: instances::ResidentLookup,
    operations: operations::OperationReadiness,
    #[cfg(any(test, feature = "test-util"))]
    metrics: Arc<ExecutionMetrics>,
}

use super::super::state::ScheduleResult;

impl ScheduleNotification {
    pub(super) fn for_host(
        queue: &Arc<super::ReadyQueue>,
        lookup: instances::ResidentLookup,
        operations: operations::OperationReadiness,
        #[cfg(any(test, feature = "test-util"))] metrics: Arc<ExecutionMetrics>,
    ) -> Arc<dyn ReadySignal> {
        Arc::new(Self {
            queue: Arc::downgrade(queue),
            lookup,
            operations,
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
            if !self.operations.deliverable(notice) {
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
