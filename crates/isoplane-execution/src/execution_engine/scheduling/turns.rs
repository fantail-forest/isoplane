use std::sync::Arc;
use tokio::time::Instant;

#[cfg(test)]
use isoplane_contracts::guest::invocation::DispatchKind;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{EntryError, SliceEntry, SlicePermit, WasmSandbox};

use super::{SliceScheduler, WakeReservation};
use crate::execution_engine::{
    completion::{BoundaryAction, InvocationCompletion, InvocationOwner, TurnRecovery},
    first_activation,
    instances::{self, WakeHandle},
    operations,
    state::{ExecutionLease, PlacementError, StartLease, UnstartedCause, UnstartedInvocation},
};

#[cfg(test)]
use super::Visit;
#[cfg(test)]
use std::time::Duration;

impl SliceScheduler {
    pub(super) fn run_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
        let owner = job.owner().clone();
        owner.in_scope(|| self.run_owned_dispatch(job));
    }

    /// Consume a worker turn only for the restore. Permission to enter
    /// the restored store is sought on a fresh turn after selection.
    pub(super) fn restore_candidate(
        self: &Arc<Self>,
        mut job: UnstartedInvocation,
        permit: first_activation::RestorePermit,
    ) {
        let owner = job.owner().clone();
        let result = owner.in_scope(|| {
            let request = owner.placement()?;
            tracing::info_span!("acquire", placement = "first_restore")
                .in_scope(|| self.instances.restore_candidate(&request, permit))
        });
        match result {
            Ok(store) => {
                job.hold_restored(store);
                self.return_unstarted(Box::new(job));
            }
            Err(cause) => {
                InvocationCompletion::finish_unstarted(job, UnstartedCause::Placement(cause))
            }
        }
    }

    /// Failed placement never takes the accepted owner away from this turn.
    pub(super) fn reserve_start(
        &self,
        mut job: UnstartedInvocation,
    ) -> Result<StartLease, (Box<UnstartedInvocation>, PlacementError)> {
        let lease = job
            .owner()
            .placement()
            .map_err(PlacementError::from)
            .and_then(|request| self.instances.acquire(&request, job.take_restored()));
        match lease {
            Ok(lease) => Ok(lease.bind(job)),
            Err(error) => Err((Box::new(job), error)),
        }
    }

    fn run_owned_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
        match self.reserve_start(job) {
            Ok(lease) => self.begin_dispatch(lease),
            Err((job, cause)) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause))
            }
        }
    }

    fn begin_dispatch(self: &Arc<Self>, start: StartLease) {
        let deferred = self.instances.claim_start(start, |execution, start| {
            match WasmSandbox::claim(execution.store()) {
                Ok(permit) => self.enter_start(execution, start, permit),
                Err(error) => {
                    // The instance owns this reservation until a later
                    // wake can enter the store or completion withdraws it.
                    self.instances.queue_start(start, Instant::now());
                    self.refused_claim(execution, error);
                }
            }
        });
        if let Some(handle) = deferred {
            self.ready.push_wake(&handle);
        }
    }

    fn refused_claim(&self, execution: &ExecutionLease<'_>, error: EntryError) {
        if self
            .completion
            .settle(&self.instances.settlement(execution), Err(error))
            == BoundaryAction::Retry
        {
            self.wait_for_store(&execution.wake_handle());
        }
    }

    /// No start or operation leaves its current owner before this returns
    /// a permit carrying both the backend and its accounting clock.
    pub(super) fn claim_pending<'s>(
        &self,
        execution: &'s ExecutionLease<'_>,
    ) -> Option<SlicePermit<'s>> {
        match WasmSandbox::claim(execution.store()) {
            Ok(guard) => Some(guard),
            Err(error) => {
                self.refused_claim(execution, error);
                None
            }
        }
    }

    /// Keep a single wake off the runnable lanes until the reservation
    /// returns. Shutdown owns all queued starts even if this wait is cancelled.
    fn wait_for_store(&self, handle: &WakeHandle) {
        let Some(wake) = WakeReservation::reserve(handle) else {
            return;
        };
        let ready = Arc::downgrade(&self.ready);
        self.tasks.spawn(async move {
            wake.handle().available().await;
            if let Some(queue) = ready.upgrade() {
                queue.push_reserved(wake);
            }
        });
    }

    fn enter_start(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        start: StartLease,
        guard: SlicePermit<'_>,
    ) {
        let lease = self.instances.settlement(execution);
        let (permit, record, owner) = match self.instances.start(start, guard) {
            instances::StartDecision::Enter {
                permit,
                record,
                owner,
            } => (permit, record, owner),
            instances::StartDecision::Withdraw {
                job,
                release,
                reason,
            } => {
                if matches!(release, instances::Release::Evict) {
                    self.completion.evict_instance(&lease);
                }
                match reason {
                    instances::Withdrawal::Retry => self.return_unstarted(job),
                    instances::Withdrawal::Failed(error) => InvocationCompletion::finish_unstarted(
                        *job,
                        UnstartedCause::Placement(error),
                    ),
                }
                return;
            }
        };
        self.ready.note_dispatch();
        if self.completion.before_start(&lease, &owner).is_some() {
            return;
        }
        let budget = owner.next_budget();
        owner.begin_slice();
        let outcome = tracing::info_span!("guest_slice")
            .in_scope(|| WasmSandbox::run(permit, SliceEntry::Start(&record), budget));

        // A completion that landed while the dispatch was Hot waited on the
        // reentrancy rule; hand the instance to the wake lane for it.
        if self.completion.settle(&lease, Ok((&owner, outcome))) != BoundaryAction::Discard {
            self.schedule_remaining(execution);
        }
    }

    /// Runs one guest slice, then returns remaining work to the queue.
    pub(super) fn run_reserved_wake(
        self: &Arc<Self>,
        wake: WakeReservation,
        recovery: &mut Option<TurnRecovery>,
    ) {
        wake.visit(&self.ready, |turn| self.visit_wake(turn, recovery));
    }

    fn visit_wake(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        recovery: &mut Option<TurnRecovery>,
    ) {
        let lease = self.instances.settlement(execution);
        if lease
            .active_registration()
            .is_some_and(|entry| self.completion.kill_after_grace(&lease, &entry))
        {
            return;
        }
        let request_ready = self.has_starts(execution.id()) || self.has_runnable(execution.id());
        let background_first = execution.wakes().prefer_background(request_ready);
        if !(background_first && self.run_background(execution, recovery)) {
            execution
                .wakes()
                .selected(operations::Selection::Foreground);
            if !self.begin_joined(execution, recovery) {
                self.run_woken(execution, recovery);
            }
        }
        self.schedule_remaining(execution);
    }

    /// Begins one dispatch that joined while another slice held the instance.
    fn begin_joined(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        recovery: &mut Option<TurnRecovery>,
    ) -> bool {
        if !self.instances.has_starts(execution.id()) {
            return false;
        }
        let Some(permit) = self.claim_pending(execution) else {
            return true;
        };
        let Some(start) = self.instances.next_start(execution.id()) else {
            return false;
        };
        *recovery = Some(start.recovery());
        let owner = start.owner().clone();
        owner.in_scope(|| self.enter_start(execution, start, permit));
        true
    }

    pub(super) fn has_starts(&self, instance: InstanceId) -> bool {
        self.instances.has_starts(instance)
    }

    /// Skip stale deliveries but run at most one guest slice per wake.
    fn run_woken(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        recovery: &mut Option<TurnRecovery>,
    ) {
        if !self
            .completion
            .check_parked(&self.instances.settlement(execution))
        {
            return;
        }

        loop {
            // The instance is entered before the result is taken out, so a
            // result is never pulled with nowhere to deliver it. A busy
            // instance drains the result itself when its call returns.
            let Some(guard) = self.claim_pending(execution) else {
                return;
            };
            let Some(ticket) = self
                .operations
                .next(execution.id(), operations::Selection::Foreground)
            else {
                return;
            };
            let Some(parked) = self.instances.parked(execution, ticket.destination()) else {
                self.operations.abandon(ticket);
                continue;
            };
            let ready = match self.operations.take(&guard, &ticket) {
                operations::OperationRead::Ready(ready) => ready,
                operations::OperationRead::Pending => return,
                operations::OperationRead::Stale => continue,
            };
            *recovery = Some(parked.recovery());
            let owner = parked.enter();
            return owner.in_scope(|| self.run_woken_slice(execution, guard, ready, &owner));
        }
    }

    /// Resume the same dispatch on its remaining budget.
    fn run_woken_slice(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        guard: SlicePermit<'_>,
        ready: crate::execution_engine::operations::Ready,
        owner: &Arc<InvocationOwner>,
    ) {
        // The budget binds the dispatch, so a wake resumes with what earlier
        // slices burned; otherwise a guest could park and wake indefinitely on
        // a fresh budget each time.
        let budget = owner.next_budget();
        if let Some(waited) = ready.waited {
            owner.add_thread_wait(waited);
        }

        owner.begin_slice();
        let outcome = tracing::info_span!("guest_slice").in_scope(|| {
            WasmSandbox::run(
                guard,
                SliceEntry::Resume {
                    dispatch: ready.dispatch,
                    operation: ready.future,
                    result: &ready.result,
                },
                budget,
            )
        });
        self.completion
            .settle(&self.instances.settlement(execution), Ok((owner, outcome)));
    }

    /// Whether a request has a result it can run now.
    pub(super) fn has_runnable(&self, instance: InstanceId) -> bool {
        self.operations.has_runnable(instance)
    }
}

#[cfg(test)]
mod tests;
