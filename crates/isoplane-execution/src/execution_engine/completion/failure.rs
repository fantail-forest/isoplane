use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::EntryError;

use super::{
    BoundaryAction, InvocationCompletion, InvocationOwner, InvocationReply, Responder,
    TerminalReason,
};
use crate::execution_engine::{
    instances::{self, WithdrawnStart},
    state::{PlacementError, SettlementLease, UnstartedCause, UnstartedInvocation},
};

/// Retained outside the unwind boundary of one worker turn. Before entry
/// the request may still need an answer even if no instance was assigned.
pub(in crate::execution_engine) struct TurnRecovery {
    owner: Arc<InvocationOwner>,
    pending: Option<Responder>,
}

impl TurnRecovery {
    pub(in crate::execution_engine) fn owner(&self) -> &Arc<InvocationOwner> {
        &self.owner
    }

    pub(in crate::execution_engine) fn start(
        owner: Arc<InvocationOwner>,
        responder: Responder,
    ) -> Self {
        Self {
            owner,
            pending: Some(responder),
        }
    }

    pub(in crate::execution_engine) fn active(owner: &Arc<InvocationOwner>) -> Self {
        Self {
            owner: owner.clone(),
            pending: None,
        }
    }
}

/// A single decision supplies the terminal reason, pre-commit status
/// and retry hint. Failed acquisition carries the hint even on a 500.
#[derive(Clone, Copy)]
pub(super) struct HostFailure {
    reason: TerminalReason,
    status: u16,
    retry_after: bool,
}

impl HostFailure {
    pub(super) const DISCARDED: Self = Self::unavailable(TerminalReason::InstanceDiscarded);
    pub(super) const GRACE_EXPIRED: Self =
        Self::unavailable(TerminalReason::CancellationGraceExpired);
    pub(super) const PANIC: Self = Self::internal(TerminalReason::HostPanic);
    const STOPPED: Self = Self::unavailable(TerminalReason::Stopped);
    const ENTRY_REFUSED: Self = Self::unavailable(TerminalReason::EntryRefused);
    const BUSY: Self = Self::unavailable(TerminalReason::InstanceCapacityUnavailable);
    const ACQUISITION: Self = Self::internal(TerminalReason::AcquisitionFailed);

    const fn unavailable(reason: TerminalReason) -> Self {
        Self {
            reason,
            status: 503,
            retry_after: false,
        }
    }

    const fn internal(reason: TerminalReason) -> Self {
        Self {
            reason,
            status: 500,
            retry_after: false,
        }
    }

    fn with_retry_after(self) -> Self {
        Self {
            retry_after: true,
            ..self
        }
    }

    pub(super) fn select(self, owner: &InvocationOwner) {
        owner.select(self.reason, self.status);
    }

    fn code(self) -> &'static str {
        match self.reason {
            TerminalReason::EntryRefused => "instance_unavailable",
            TerminalReason::Shed => "shed",
            _ => self.reason.label(),
        }
    }

    pub(super) fn reply(self, owner: &InvocationOwner) -> InvocationReply {
        let reply = owner.failure_result(self.status, self.code());
        if self.retry_after {
            reply.with_retry_after()
        } else {
            reply
        }
    }

    fn before_entry(self, job: UnstartedInvocation) {
        let (owner, responder) = job.withdraw();
        self.select(&owner);
        owner.finish();
        owner.answer(&responder, self.reply(&owner));
    }

    pub(super) fn lost_start(start: WithdrawnStart) {
        Self::ENTRY_REFUSED.withdraw(start);
    }

    fn withdraw(self, start: WithdrawnStart) {
        let (failure, job) = match start {
            WithdrawnStart::Joined(job) if self.reason == TerminalReason::EntryRefused => {
                (Self::DISCARDED.with_retry_after(), job)
            }
            WithdrawnStart::Joined(job) | WithdrawnStart::Primary(job) => (self, job),
        };
        let owner = job.owner().clone();
        owner.in_scope(|| failure.before_entry(job));
    }
}

impl InvocationCompletion {
    /// A failed claim is terminal for every owner tied to this store.
    /// No slice ran, so there is no new usage or budget donation.
    pub(super) fn end_refused_turn(
        &self,
        slot: &SettlementLease<'_>,
        error: EntryError,
    ) -> BoundaryAction {
        let failure = match error {
            EntryError::Discarded => HostFailure::ENTRY_REFUSED,
            EntryError::ClockUnavailable => {
                HostFailure::internal(TerminalReason::OccupancyClockUnavailable)
            }
            EntryError::Busy => return BoundaryAction::Retry,
        };
        self.withdraw_turn(slot, failure)
    }

    /// A worker lease was refused before a store could be claimed. This
    /// wake had no match deadline and cannot expire an accepted request.
    pub(in crate::execution_engine) fn refuse_wake(
        &self,
        slot: &SettlementLease<'_>,
        cause: PlacementError,
    ) {
        let failure = match cause {
            PlacementError::Stopped => HostFailure::STOPPED,
            PlacementError::HostPanic => HostFailure::PANIC,
            PlacementError::Busy => HostFailure::BUSY,
            other => {
                tracing::warn!(instance = %slot.id(), error = %other, "worker turn unavailable");
                HostFailure::ACQUISITION
            }
        };
        self.withdraw_turn(slot, failure);
    }

    /// Claim disposal before touching the active set. An intervening
    /// placement or reclamation claim owns a withdrawn idle store.
    fn withdraw_turn(&self, slot: &SettlementLease<'_>, failure: HostFailure) -> BoundaryAction {
        slot.withdraw_refused(
            |work| self.end_stopped(work, failure),
            |start| failure.withdraw(start),
        );
        BoundaryAction::Discard
    }

    /// The worker and store guards have unwound. Classify the responsible
    /// owner here and give any other occupants their collateral failure.
    pub(in crate::execution_engine) fn recover(
        &self,
        interrupted: TurnRecovery,
        turn: Option<instances::InterruptedTurn<'_>>,
    ) {
        let TurnRecovery { owner, pending } = interrupted;
        let failure = HostFailure::PANIC;
        failure.select(&owner);
        let _response_settlement;
        let _completion = owner.settlement();
        if let Some(turn) = turn {
            let did = owner.dispatch_id();
            _response_settlement = turn.scopes().and_then(|scopes| {
                let stream = scopes
                    .dispatch(did)
                    .and_then(|dispatch| dispatch.scope.take_reply());
                scopes.end_dispatch(did);
                stream.map(|stream| {
                    stream.fail(failure.code().into());
                    stream.settlement()
                })
            });
            self.operations
                .finish(owner.operations(turn.instance()), None);
            let sender = turn.finish(
                |work| self.end_stopped(work, HostFailure::DISCARDED),
                HostFailure::lost_start,
            );
            // Answer last, so a caller never sees its instance still resident.
            if let Some(sender) = sender {
                owner.answer(&sender, failure.reply(&owner));
            }
        }
        if let Some(sender) = pending {
            owner.answer(&sender, failure.reply(&owner));
        }
    }

    pub(in crate::execution_engine) fn stop_active(&self, stopped: instances::StoppedWork<'_>) {
        self.end_stopped(stopped, HostFailure::STOPPED);
    }

    /// Complete the group outside the occupancy lock. Retain the request
    /// lease through final accounting and transport settlement.
    fn end_stopped(&self, stopped: instances::StoppedWork<'_>, failure: HostFailure) {
        let instances::StoppedWork {
            instance,
            scopes,
            dispatches,
        } = stopped;
        for dispatch in dispatches {
            let owner = dispatch.owner();
            failure.select(owner);
            let state = scopes.and_then(|scopes| scopes.dispatch(owner.dispatch_id()));
            let stream = state.as_ref().and_then(|state| state.scope.take_reply());
            let _response = stream.as_ref().map(|stream| stream.clone().settlement());
            let _completion = owner.settlement();
            if let Some(stream) = stream {
                stream.fail(failure.code().into());
            }
            if let Some(state) = state {
                state.request_cancellation();
            }
            if let Some(scopes) = scopes {
                scopes.end_dispatch(owner.dispatch_id());
            }
            self.operations.finish(owner.operations(instance), None);
            if let Some(sender) = dispatch.responder() {
                owner.answer(sender, failure.reply(owner));
            }
        }
        if scopes.is_none() {
            self.operations.release_instance(instance);
        }
    }

    pub(in crate::execution_engine) fn stop_unstarted(job: UnstartedInvocation) {
        Self::finish_unstarted(job, UnstartedCause::HostStop);
    }

    /// Already accepted work has no refusal channel. The queue, worker,
    /// join reservation or stop path must transfer the unique job here.
    pub(in crate::execution_engine) fn finish_unstarted(
        job: UnstartedInvocation,
        cause: UnstartedCause,
    ) {
        use UnstartedCause::Placement;
        let failure = match cause {
            UnstartedCause::Shed => {
                HostFailure::unavailable(TerminalReason::Shed).with_retry_after()
            }
            UnstartedCause::HostStop | Placement(PlacementError::Stopped) => HostFailure::STOPPED,
            UnstartedCause::Cancelled | Placement(PlacementError::Cancelled) => HostFailure {
                reason: TerminalReason::RequestCancelled,
                status: 499,
                retry_after: false,
            },
            UnstartedCause::Expired | Placement(PlacementError::Expired) => {
                HostFailure::unavailable(TerminalReason::Expired)
            }
            Placement(
                PlacementError::Stale
                | PlacementError::Selection(isoplane_contracts::lifecycle::LifecycleError::Stale),
            ) => HostFailure::DISCARDED,
            Placement(PlacementError::HostPanic) => HostFailure::PANIC,
            Placement(PlacementError::Pressure) => {
                HostFailure::unavailable(TerminalReason::MemoryCapacityUnavailable)
                    .with_retry_after()
            }
            Placement(PlacementError::Busy) => HostFailure::BUSY.with_retry_after(),
            Placement(
                PlacementError::IdentifiersExhausted
                | PlacementError::CapacityUnavailable
                | PlacementError::Selection(_)
                | PlacementError::Settings(_),
            ) => HostFailure::ACQUISITION.with_retry_after(),
            Placement(PlacementError::Activation(error)) => {
                job.owner().record_activation_error(&error);
                HostFailure::ACQUISITION.with_retry_after()
            }
        };
        failure.before_entry(job);
    }
}
