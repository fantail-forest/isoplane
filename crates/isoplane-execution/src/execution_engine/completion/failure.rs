use std::sync::Arc;

use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::EntryError;

use super::{BoundaryAction, InvocationCompletion, InvocationOwner, TerminalReason};
use crate::execution_engine::{
    admission::request::{answer, InvocationReply, Responder},
    instances::{
        self,
        resident::{ResidentInstance, TransitionError},
    },
    lifecycle::Registration,
    state::{PlacementError, UnstartedCause, UnstartedInvocation},
};

/// Retained outside the unwind boundary of one worker turn. Before entry
/// the request may still need an answer even if no instance was assigned.
pub(in crate::execution_engine) struct TurnRecovery {
    owner: Arc<InvocationOwner>,
    pending: Option<Responder>,
}

impl TurnRecovery {
    pub(in crate::execution_engine) fn start(job: &UnstartedInvocation) -> Self {
        Self {
            owner: job.completion.clone(),
            pending: Some(job.responder.clone()),
        }
    }

    pub(in crate::execution_engine) fn active(owner: &Arc<InvocationOwner>) -> Self {
        Self {
            owner: owner.clone(),
            pending: None,
        }
    }
}

impl InvocationCompletion {
    /// Rejection precedes ownership transfer. No terminal outcome or
    /// breaker feedback belongs to a job that never entered the queue.
    pub(in crate::execution_engine) fn reject_submission(
        job: UnstartedInvocation,
        rejection: super::AdmissionRejection,
    ) {
        let id = job.rec.dispatch_id;
        let reply = match &rejection {
            super::AdmissionRejection::Breaker(_) => {
                InvocationReply::breaker_rejected(id, rejection.code())
            }
            super::AdmissionRejection::Queue(_) => InvocationReply::shed(id),
        };
        job.completion.reject(rejection);
        answer(&job.responder, reply);
    }

    /// Ends an instance that refused to park after a slice: the dispatches
    /// still on it and the starts queued for it fail, and it leaves the executor
    /// and its pool.
    pub(in crate::execution_engine) fn end_unparkable_instance(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        refused: TransitionError,
    ) {
        self.instances
            .note_refused_transition(entry.tenant(), refused);
        self.end_instance(
            slot,
            TerminalReason::InstanceDiscarded,
            503,
            "instance_discarded",
        );
    }

    /// A failed claim is terminal for every owner tied to this store.
    /// No slice ran, so there is no new usage or budget donation.
    pub(super) fn end_refused_turn(
        &self,
        slot: &Arc<ResidentInstance>,
        error: EntryError,
    ) -> BoundaryAction {
        let (reason, status, code) = match error {
            EntryError::Discarded => (TerminalReason::EntryRefused, 503, "instance_unavailable"),
            EntryError::ClockUnavailable => (
                TerminalReason::OccupancyClockUnavailable,
                500,
                "occupancy_clock_unavailable",
            ),
            EntryError::Busy => return BoundaryAction::Retry,
        };
        self.withdraw_turn(slot, reason, status, code)
    }

    /// A worker lease was refused before a store could be claimed. This
    /// wake had no match deadline and cannot expire an accepted request.
    pub(in crate::execution_engine) fn refuse_wake(
        &self,
        slot: &Arc<ResidentInstance>,
        cause: PlacementError,
    ) {
        let (reason, status) = match cause {
            PlacementError::Stopped => (TerminalReason::Stopped, 503),
            PlacementError::HostPanic => (TerminalReason::HostPanic, 500),
            PlacementError::Busy => (TerminalReason::InstanceCapacityUnavailable, 503),
            other => {
                tracing::warn!(instance = %slot.id(), error = %other, "worker turn unavailable");
                (TerminalReason::AcquisitionFailed, 500)
            }
        };
        self.withdraw_turn(slot, reason, status, reason.label());
    }

    /// Claim disposal before touching the active set. An intervening
    /// placement or reclamation claim owns a withdrawn idle store.
    fn withdraw_turn(
        &self,
        slot: &Arc<ResidentInstance>,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) -> BoundaryAction {
        if !self.instances.withdraw_refused(slot) {
            return BoundaryAction::Discard;
        }
        for dispatch in self.instances.active_dispatch_ids(slot.id()) {
            self.end_on_stopped_instance(slot, dispatch, reason, status, code);
        }
        self.end_queued_starts(slot.id(), reason, status);
        self.instances.forget(slot);
        slot.discard();
        BoundaryAction::Discard
    }

    /// Refuses every start queued for an instance that has ended, each
    /// giving up the place it held there. A queued start is otherwise begun
    /// by a wake, and an ended instance is not woken again.
    pub(in crate::execution_engine) fn refuse_queued_starts(&self, instance: InstanceId) {
        self.end_queued_starts(instance, TerminalReason::EntryRefused, 503);
    }

    fn end_queued_starts(&self, instance: InstanceId, reason: TerminalReason, status: u16) {
        self.instances.withdraw_starts(instance, |job, joined| {
            let owner = job.completion.clone();
            owner.in_scope(|| {
                if reason == TerminalReason::EntryRefused && joined {
                    Self::refuse_joined_start(job);
                } else {
                    Self::finish_before_entry(job, reason, status);
                }
            });
        });
    }

    /// Answers a dispatch that reserved a place on an instance which ended
    /// before the dispatch began there, and gives the place up.
    fn refuse_joined_start(job: UnstartedInvocation) {
        if let Some(upload) = job.upload {
            upload.close();
        }
        job.completion
            .select(TerminalReason::InstanceDiscarded, 503);
        let _completion = job.completion.settlement();
        job.completion.answer(
            &job.responder,
            InvocationReply {
                status: 503,
                body: bytes::Bytes::from_static(b"instance_discarded"),
                ..InvocationReply::shed(job.rec.dispatch_id)
            },
        );
    }

    /// The worker and store guards have unwound. Classify the responsible
    /// owner here and give any other occupants their collateral failure.
    pub(in crate::execution_engine) fn recover(&self, interrupted: TurnRecovery) {
        let TurnRecovery { owner, pending } = interrupted;
        owner.select(TerminalReason::HostPanic, 500);
        self.end_interrupted(&owner);
        if let Some(sender) = pending {
            owner.answer(&sender, owner.failure_result(500, "host_panic"));
        }
    }

    /// Match the exact owner even when a caller reused a dispatch ID.
    fn end_interrupted(&self, owner: &Arc<InvocationOwner>) {
        let _response_settlement;
        let _completion = owner.settlement();
        let Some(id) = owner.instance() else {
            return;
        };
        let did = owner.dispatch_id();
        let tx = match self.instances.claim_response(id, owner) {
            instances::ResponseClaim::Stale => return,
            instances::ResponseClaim::Answered => None,
            instances::ResponseClaim::Open(sender) => Some(sender),
        };
        _response_settlement = self.instances.resident(id).and_then(|slot| {
            let stream = slot
                .scopes()
                .dispatch(did)
                .and_then(|dispatch| dispatch.scope.take_reply());
            slot.scopes().end_dispatch(did);
            stream.map(|stream| {
                stream.fail("host_panic".into());
                stream.settlement()
            })
        });
        self.operations.finish(id, did, None);
        self.instances.remove_active(id, did);
        // The panic may have left the instance's host state inconsistent, so
        // the dispatches still on it fail with it.
        if let Some(slot) = self.instances.resident(id) {
            for dispatch in self.instances.active_dispatch_ids(id) {
                self.end_on_stopped_instance(
                    &slot,
                    dispatch,
                    TerminalReason::InstanceDiscarded,
                    503,
                    "instance_discarded",
                );
            }
            self.refuse_queued_starts(id);
            slot.discard();
            self.instances.forget(&slot);
        } else {
            self.operations.release_instance(id);
        }
        // Answered last, so a caller never sees its instance still resident.
        if let Some(tx) = tx {
            owner.answer(&tx, owner.failure_result(500, "host_panic"));
        }
    }

    /// Answers and ends a dispatch whose instance is going away without a
    /// further slice.
    pub(in crate::execution_engine) fn end_on_stopped_instance(
        &self,
        slot: &Arc<ResidentInstance>,
        dispatch: u64,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        let Some(active) = self.instances.remove_active(slot.id(), dispatch).dispatch else {
            return;
        };
        let owner = active.owner();
        owner.select(reason, status);
        let stream = slot
            .scopes()
            .dispatch(dispatch)
            .and_then(|state| state.scope.take_reply());
        let _response = stream.as_ref().map(|stream| stream.clone().settlement());
        let _completion = owner.settlement();
        if let Some(stream) = stream {
            stream.fail(code.into());
        }
        if let Some(state) = slot.scopes().dispatch(dispatch) {
            state.request_cancellation();
        }
        slot.scopes().end_dispatch(dispatch);
        self.operations.finish(slot.id(), dispatch, None);
        if let Some(sender) = active.responder() {
            owner.answer(sender, owner.failure_result(status, code));
        }
    }
}

impl InvocationCompletion {
    pub(in crate::execution_engine) fn stop_unstarted(job: UnstartedInvocation) {
        Self::finish_unstarted(job, UnstartedCause::HostStop);
    }

    /// Already accepted work has no refusal channel. The queue, worker,
    /// join reservation or stop path must transfer the unique job here.
    pub(in crate::execution_engine) fn finish_unstarted(
        job: UnstartedInvocation,
        cause: UnstartedCause,
    ) {
        let (reason, status) = match cause {
            UnstartedCause::HostStop => (TerminalReason::Stopped, 503),
            UnstartedCause::Cancelled => (TerminalReason::RequestCancelled, 499),
            UnstartedCause::Expired => (TerminalReason::Expired, 503),
            UnstartedCause::Shed => (TerminalReason::Shed, 503),
            UnstartedCause::Placement(failure) => match failure {
                PlacementError::Cancelled => (TerminalReason::RequestCancelled, 499),
                PlacementError::Expired => (TerminalReason::Expired, 503),
                PlacementError::Stale
                | PlacementError::Selection(isoplane_contracts::lifecycle::LifecycleError::Stale) => {
                    (TerminalReason::InstanceDiscarded, 503)
                }
                PlacementError::Selection(_) => (TerminalReason::AcquisitionFailed, 500),
                PlacementError::HostPanic => (TerminalReason::HostPanic, 500),
                PlacementError::Stopped => (TerminalReason::Stopped, 503),
                PlacementError::Pressure => (TerminalReason::MemoryCapacityUnavailable, 503),
                PlacementError::Busy => (TerminalReason::InstanceCapacityUnavailable, 503),
                PlacementError::Activation(error) | PlacementError::Acquisition(error) => {
                    job.completion.record_acquisition_error(&error);
                    (TerminalReason::AcquisitionFailed, 500)
                }
            },
        };
        Self::finish_before_entry(job, reason, status);
    }

    fn finish_before_entry(job: UnstartedInvocation, reason: TerminalReason, status: u16) {
        drop(job.provisional);
        if let Some(upload) = job.upload {
            upload.close();
        }
        drop(job.stream);
        job.completion.select(reason, status);
        job.completion.finish();
        let reply = match reason {
            TerminalReason::Shed => InvocationReply::shed(job.rec.dispatch_id),
            TerminalReason::InstanceCapacityUnavailable
            | TerminalReason::MemoryCapacityUnavailable => {
                let mut reply = job.completion.failure_result(status, reason.label());
                reply.headers = InvocationReply::retry_headers();
                reply
            }
            _ => job.completion.failure_result(status, reason.label()),
        };
        job.completion.answer(&job.responder, reply);
    }
}

impl InvocationCompletion {
    /// Called after worker and placement admission have stopped.
    pub(in crate::execution_engine) fn stop_active(&self) {
        self.instances
            .close_requests(Self::stop_unstarted, |id, dispatches| {
                let slot = self.instances.resident(id);
                for dispatch in dispatches {
                    let owner = dispatch.owner();
                    owner.select(TerminalReason::Stopped, 503);
                    let state = slot
                        .as_ref()
                        .and_then(|slot| slot.scopes().dispatch(owner.dispatch_id()));
                    let stream = state.as_ref().and_then(|state| state.scope.take_reply());
                    let _response = stream.as_ref().map(|stream| stream.clone().settlement());
                    let _completion = owner.settlement();
                    if let Some(stream) = stream {
                        stream.fail("cell_stopped".into());
                    }
                    if let Some(state) = state {
                        state.request_cancellation();
                    }
                    if let Some(slot) = &slot {
                        slot.scopes().end_dispatch(owner.dispatch_id());
                    }
                    self.operations.finish(id, owner.dispatch_id(), None);
                    if let Some(sender) = dispatch.responder() {
                        owner.answer(sender, owner.failure_result(503, "cell_stopped"));
                    }
                }
                if let Some(slot) = slot {
                    slot.discard();
                    self.instances.forget(&slot);
                } else {
                    self.operations.release_instance(id);
                }
            });
    }
}
