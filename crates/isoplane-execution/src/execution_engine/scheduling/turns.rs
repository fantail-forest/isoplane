use std::sync::Arc;
use tokio::time::Instant;

#[cfg(test)]
use isoplane_contracts::guest::invocation::DispatchKind;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{EntryError, SliceEntry, SlicePermit, WasmSandbox};

use super::{SliceScheduler, WakeReservation};
use crate::execution_engine::{
    completion::{BoundaryAction, InvocationCompletion, InvocationOwner, TurnRecovery},
    instances::{self, WakeHandle},
    operations,
    state::{ExecutionLease, StartLease, UnstartedCause},
};

#[cfg(test)]
use super::Visit;
#[cfg(test)]
use std::time::Duration;

impl SliceScheduler {
    pub(super) fn begin_dispatch(self: &Arc<Self>, start: StartLease) {
        let deferred = self.instances.claim_start(start, |execution, start| {
            match WasmSandbox::claim(execution.store()) {
                Ok(permit) => {
                    self.enter_start(execution, start, permit);
                    self.schedule_remaining(execution);
                }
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
        self.note_dispatch();
        if self.completion.before_start(&lease, &owner).is_some() {
            return;
        }
        self.run_slice(&lease, &owner, permit, SliceEntry::Start(&record));
    }

    /// A start, a resumed request and a background turn consume the
    /// same kind of permit. Settle the report before releasing the lease.
    pub(super) fn run_slice(
        &self,
        lease: &crate::execution_engine::state::SettlementLease<'_>,
        owner: &Arc<InvocationOwner>,
        permit: SlicePermit<'_>,
        entry: SliceEntry<'_>,
    ) {
        let budget = owner.begin_slice();
        let outcome =
            tracing::info_span!("guest_slice").in_scope(|| WasmSandbox::run(permit, entry, budget));
        self.completion.settle(lease, Ok((owner, outcome)));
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
        if self.completion.kill_after_grace(&lease) {
            return;
        }
        let background_first = execution
            .wakes()
            .prefer_background(self.foreground_ready(execution.id()));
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

    fn foreground_ready(&self, instance: InstanceId) -> bool {
        self.instances.has_starts(instance) || self.operations.has_runnable(instance)
    }

    /// Choose the next visit once per exclusive turn, including a wake
    /// that ran a queued join. No busy worker waits for another turn.
    pub(super) fn schedule_remaining(&self, execution: &ExecutionLease<'_>) {
        if !execution.can_continue() {
            return;
        }
        if self.foreground_ready(execution.id()) {
            self.ready.push_wake(&execution.wake_handle());
        }
        execution.background().schedule(&self.tasks);
    }

    /// Skip stale deliveries but run at most one guest slice per wake.
    fn run_woken(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        recovery: &mut Option<TurnRecovery>,
    ) {
        let lease = self.instances.settlement(execution);
        if !self.completion.check_parked(&lease) {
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
            return owner.in_scope(|| {
                if let Some(waited) = ready.waited {
                    owner.add_thread_wait(waited);
                }
                self.run_slice(
                    &lease,
                    &owner,
                    guard,
                    SliceEntry::Resume {
                        dispatch: ready.dispatch,
                        operation: ready.operation,
                        result: &ready.result,
                    },
                );
            });
        }
    }
}

#[cfg(test)]
mod tests;
