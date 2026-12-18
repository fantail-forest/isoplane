use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

#[cfg(test)]
use isoplane_contracts::guest::invocation::DispatchKind;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{EntryError, SliceEntry, SlicePermit, WasmSandbox};

use super::{workers::IN_FLIGHT, SliceScheduler, WakeItem};
use crate::execution_engine::{
    completion::{BoundaryAction, InvocationCompletion, InvocationOwner},
    first_activation,
    instances::{self, idle::Allocation, resident::ResidentInstance},
    operations,
    state::{self, InstanceLease, UnstartedCause, UnstartedInvocation},
};

#[cfg(test)]
use super::Visit;

impl SliceScheduler {
    pub(in crate::execution_engine) fn run_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
        let owner = job.completion.clone();
        owner.in_scope(|| self.run_owned_dispatch(job));
    }

    /// Consume a worker turn only for the restore. Permission to enter
    /// the restored store is sought on a fresh turn after selection.
    pub(in crate::execution_engine) fn restore_candidate(
        self: &Arc<Self>,
        mut job: UnstartedInvocation,
        permit: first_activation::RestorePermit,
    ) {
        let owner = job.completion.clone();
        let restored = owner.in_scope(|| {
            tracing::info_span!("acquire", placement = "first_restore").in_scope(|| {
                self.instances
                    .restore_candidate(&owner.placement()?, permit)
            })
        });
        let restored = match restored {
            Ok(store) => store,
            Err(error) => {
                return InvocationCompletion::finish_unstarted(
                    job,
                    UnstartedCause::Placement(error),
                )
            }
        };
        job.provisional = Some(restored);
        self.return_unstarted(Box::new(job));
    }

    fn run_owned_dispatch(self: &Arc<Self>, mut job: UnstartedInvocation) {
        IN_FLIGHT.replace(Some(Arc::downgrade(&job.completion)));
        let lease = match job.provisional.take() {
            Some(restored) => self
                .instances
                .publish(job.completion.registration(), restored),
            None => match job
                .completion
                .placement()
                .and_then(|request| self.instances.acquire(&request))
            {
                Ok(lease) => lease,
                Err(cause) => {
                    return InvocationCompletion::finish_unstarted(
                        job,
                        UnstartedCause::Placement(cause),
                    )
                }
            },
        };
        let InstanceLease {
            slot,
            phase:
                state::Reservation {
                    allocation,
                    activated_for_hold,
                },
        } = lease;
        if activated_for_hold {
            job.completion.activated_for_hold();
        }
        if allocation == Allocation::Joined {
            self.start_shared(&slot, job);
        } else {
            let _execution = slot.lock_execution();
            self.begin_dispatch(&slot, job, allocation);
        }
    }

    fn start_shared(self: &Arc<Self>, slot: &Arc<ResidentInstance>, job: UnstartedInvocation) {
        match slot.try_lock_execution() {
            Some(_execution) => self.begin_dispatch(slot, job, Allocation::Joined),
            None => {
                self.instances
                    .queue_start(slot.id, Allocation::Joined, Instant::now(), job);
                self.queue_wake(slot.clone());
            }
        }
    }

    /// Begins a dispatch on `slot` and runs its first slice; the caller holds
    /// the instance's execution lock. A dispatch that joined an instance
    /// already running others ([`Allocation::Joined`]) holds a reserved
    /// place there until now.
    fn begin_dispatch(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        job: UnstartedInvocation,
        src: Allocation,
    ) {
        match WasmSandbox::claim(&slot.store) {
            Ok(permit) => self.enter_start(slot, job, src, permit),
            Err(error) => {
                // Preserve the same reservation on the same instance.
                // Completion either drains it or leaves it there for retry.
                self.instances
                    .queue_start(slot.id, src, Instant::now(), job);
                self.refused_claim(slot, error);
            }
        }
    }

    fn refused_claim(&self, slot: &Arc<ResidentInstance>, error: EntryError) {
        if self.completion.settle(InstanceLease::refused(slot, error)) == BoundaryAction::Retry {
            self.wait_for_store(slot);
        }
    }

    /// No start or operation leaves its current owner before this returns
    /// a permit carrying both the backend and its accounting clock.
    pub(super) fn claim_pending<'s>(
        &self,
        slot: &'s Arc<ResidentInstance>,
    ) -> Option<SlicePermit<'s>> {
        match WasmSandbox::claim(&slot.store) {
            Ok(guard) => Some(guard),
            Err(error) => {
                self.refused_claim(slot, error);
                None
            }
        }
    }

    /// Keep a single wake off the runnable lanes until the reservation
    /// returns. Shutdown owns all queued starts even if this wait is cancelled.
    pub(super) fn wait_for_store(&self, slot: &Arc<ResidentInstance>) {
        let Some(wake) = slot.reserve_wake() else {
            return;
        };
        let ready = Arc::downgrade(&self.ready);
        self.tasks.spawn(async move {
            WasmSandbox::available(&wake.slot.store).await;
            if let Some(queue) = ready.upgrade() {
                queue.push_reserved(wake);
            }
        });
    }

    fn enter_start(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        job: UnstartedInvocation,
        src: Allocation,
        guard: SlicePermit<'_>,
    ) {
        let (permit, record, owner) = match self.instances.start(slot, src, job, guard) {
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
                    self.completion.evict_instance(slot);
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
        self.ready
            .metrics
            .dispatches
            .fetch_add(1, Ordering::Relaxed);
        if self.completion.before_start(slot, &owner).is_some() {
            return;
        }
        let budget = owner.next_budget();
        owner.begin_slice();
        let outcome = tracing::info_span!("guest_slice")
            .in_scope(|| WasmSandbox::run(permit, SliceEntry::Start(&record), budget));

        // A completion that landed while the dispatch was Hot waited on the
        // reentrancy rule; hand the instance to the wake lane for it.
        if self
            .completion
            .settle(InstanceLease::returned(slot, &owner, outcome))
            != BoundaryAction::Discard
        {
            self.schedule_remaining(slot);
        }
    }

    pub(in crate::execution_engine) fn queue_wake(&self, slot: Arc<ResidentInstance>) {
        self.ready.push_wake(WakeItem { slot });
    }

    /// Runs one guest slice, then returns remaining work to the queue.
    pub(in crate::execution_engine) fn run_reserved_wake(
        self: &Arc<Self>,
        wake: crate::execution_engine::instances::resident::WakeReservation,
    ) {
        let slot = wake.slot.clone();
        let queue = self.ready.clone();
        let Some(_execution) = slot.claim_wake(move || queue.push_reserved(wake)) else {
            return;
        };
        self.visit_wake(&slot);
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn run_queued_wake(self: &Arc<Self>, slot: &ResidentInstance) {
        assert_eq!(self.ready.depth(), 1, "expected one queued notification");
        let Visit::Wake(wake) = self.ready.pop(0).expect("queued notification") else {
            panic!("expected wake");
        };
        assert_eq!(wake.slot.id, slot.id);
        self.run_reserved_wake(wake);
        self.ready.job_done(0);
    }

    fn visit_wake(self: &Arc<Self>, slot: &Arc<ResidentInstance>) {
        if self
            .instances
            .active_registration(slot.id)
            .is_some_and(|entry| self.completion.kill_after_grace(slot, &entry))
        {
            return;
        }
        let request_ready = self.has_starts(slot.id) || self.has_runnable(slot);
        let background_first = !request_ready || !slot.ctx.background.last_was_background();
        if !(background_first && self.run_background(slot)) {
            slot.ctx.background.ran_background(false);
            if !self.begin_joined(slot) {
                self.run_woken(slot);
            }
        }
        self.schedule_remaining(slot);
    }

    /// Begins one dispatch that joined while another slice held the instance.
    fn begin_joined(self: &Arc<Self>, slot: &Arc<ResidentInstance>) -> bool {
        if !self.instances.has_starts(slot.id) {
            return false;
        }
        let Some(permit) = self.claim_pending(slot) else {
            return true;
        };
        let Some(state::WaitingStart {
            queued,
            source,
            job,
        }) = self.instances.next_start(slot.id)
        else {
            return false;
        };
        let owner = job.completion.clone();
        self.waited_for_thread(&owner, queued.elapsed());
        IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
        owner.in_scope(|| self.enter_start(slot, job, source, permit));
        true
    }

    pub(in crate::execution_engine) fn has_starts(&self, instance: InstanceId) -> bool {
        self.instances.has_starts(instance)
    }

    /// Runs the instance's ready slices; true when none remain.
    fn run_woken(self: &Arc<Self>, slot: &Arc<ResidentInstance>) -> bool {
        let slot = slot.clone();
        if !self.completion.check_parked(&slot) {
            return true;
        }

        loop {
            // The instance is entered before the result is taken out, so a
            // result is never pulled with nowhere to deliver it. A busy
            // instance drains the result itself when its call returns.
            let Some(guard) = self.claim_pending(&slot) else {
                return true;
            };
            let Some(ticket) = self
                .operations
                .next(slot.id, operations::Selection::Foreground)
            else {
                return true;
            };
            let Some(owner) = self.instances.owner(slot.id, ticket.dispatch()) else {
                self.operations.abandon(ticket);
                continue;
            };
            let ready = match self.operations.take(&guard, &ticket) {
                operations::OperationRead::Ready(ready) => ready,
                operations::OperationRead::Pending => return true,
                operations::OperationRead::Stale => continue,
            };
            IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
            return owner.in_scope(|| self.run_woken_slice(&slot, guard, ready, &owner));
        }
    }

    /// Delivers one ready result in a slice of its dispatch. Returns true when
    /// the instance takes no more wakes in this loop.
    fn run_woken_slice(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        guard: SlicePermit<'_>,
        ready: crate::execution_engine::operations::Ready,
        owner: &Arc<InvocationOwner>,
    ) -> bool {
        // The budget binds the dispatch, so a wake resumes with what earlier
        // slices burned; otherwise a guest could park and wake indefinitely on
        // a fresh budget each time.
        let budget = owner.next_budget();
        if let Some(waited) = ready.waited {
            self.waited_for_thread(owner, waited);
        }
        slot.ctx
            .begin_slice(crate::execution_engine::now_ms(), ready.dispatch);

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
            .settle(InstanceLease::returned(slot, owner, outcome))
            == BoundaryAction::Discard
            || !self.has_runnable(slot)
    }

    /// Records how long a slice of `owner` waited for its instance's thread
    /// after it was ready to run.
    pub(in crate::execution_engine) fn waited_for_thread(
        &self,
        owner: &InvocationOwner,
        waited: Duration,
    ) {
        owner.add_thread_wait(waited);
    }

    /// Whether a request has a result it can run now.
    pub(in crate::execution_engine) fn has_runnable(&self, slot: &ResidentInstance) -> bool {
        self.operations.has_runnable(slot.id)
    }
}

#[cfg(test)]
mod tests;
