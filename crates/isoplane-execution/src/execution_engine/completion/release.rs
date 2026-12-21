use isoplane_contracts::identity::DispatchId;
use std::sync::Arc;

use super::{failure::HostFailure, BoundaryAction, InvocationCompletion};
use crate::execution_engine::{
    instances::{self, InFlight, Removal, Reuse},
    lifecycle::Registration,
    operations,
    state::SettlementLease,
};

/// Dispatch teardown returns these obligations to the caller. Declaration
/// order puts final accounting before transport release and request capacity.
struct EndedDispatch {
    _terminal: Option<super::Settlement>,
    _stream: Option<isoplane_sandbox::wasm_sandbox::ReplySettlement>,
    _dispatch: Option<InFlight>,
    abandoned: bool,
}

impl InvocationCompletion {
    /// The scheduler decides whether a parked instance needs another visit.
    pub(super) fn park_after_slice(self: &Arc<Self>, slot: &SettlementLease<'_>) -> BoundaryAction {
        if slot.park() {
            return BoundaryAction::Park;
        }
        self.discard_instance(slot);
        BoundaryAction::Discard
    }

    /// Fail remaining dispatches before withdrawing the queued starts.
    /// Reservations still held by workers are released when they find
    /// that placement can no longer enter the store.
    pub(in crate::execution_engine) fn discard_instance(&self, slot: &SettlementLease<'_>) {
        for dispatch in slot.active_dispatch_ids() {
            self.fail_dispatch(slot, dispatch, HostFailure::DISCARDED);
            self.detach(slot, dispatch);
        }
        self.evict_instance(slot);
    }

    pub(in crate::execution_engine) fn evict_instance(&self, slot: &SettlementLease<'_>) {
        slot.evict(HostFailure::lost_start);
    }

    pub(super) fn fail_dispatch(
        &self,
        slot: &SettlementLease<'_>,
        dispatch: DispatchId,
        failure: HostFailure,
    ) {
        let Some(owner) = slot.owner(dispatch) else {
            return;
        };
        failure.select(&owner);
        self.respond(slot, dispatch, failure.reply(&owner));
    }

    /// Teardown of an instance already chosen for disposal needs no
    /// coordination with the warm pool.
    pub(super) fn detach(&self, slot: &SettlementLease<'_>, did: DispatchId) {
        let removal = slot.detach(did);
        drop(self.close_scope(slot, did, removal, None));
    }

    fn close_scope(
        &self,
        slot: &SettlementLease<'_>,
        did: DispatchId,
        removal: Removal,
        keep: Option<operations::RetainedOperations>,
    ) -> EndedDispatch {
        let _settlement = slot
            .scopes()
            .dispatch(did)
            .and_then(|dispatch| dispatch.take_reply())
            .map(|stream| stream.settlement());
        let req = removal.dispatch;
        let _completion = req.as_ref().map(|owner| owner.owner().settlement());
        slot.scopes().end_dispatch(did);
        let abandoned = req.as_ref().is_some_and(|dispatch| {
            let owner = dispatch.owner();
            if !owner.is_request() {
                return false;
            }
            owner.donate_to(slot.background());
            self.operations
                .finish(owner.operations(slot.id()), keep)
                .abandoned
        });
        if removal.remaining == 0 {
            self.operations.release_idle(slot.id());
        }
        EndedDispatch {
            _terminal: _completion,
            _stream: _settlement,
            _dispatch: req,
            abandoned,
        }
    }

    /// Close one dispatch. If its store is lost, settle the other owners
    /// before releasing the terminal, stream and capacity guards.
    pub(super) fn finish_and_release(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
        entry: &Arc<Registration>,
        did: DispatchId,
        reuse: Reuse,
    ) -> BoundaryAction {
        self.release(slot, entry, did, reuse, None)
    }

    pub(super) fn release(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
        entry: &Arc<Registration>,
        did: DispatchId,
        reuse: Reuse,
        keep: Option<operations::RetainedOperations>,
    ) -> BoundaryAction {
        let (_ended, release) = slot.release(entry, did, |removal| {
            let settlement = self.close_scope(slot, did, removal, keep);
            instances::Closed {
                reuse: if settlement.abandoned {
                    Reuse::Retire
                } else {
                    reuse
                },
                settlement,
            }
        });
        match release {
            instances::Release::Discarded => BoundaryAction::Discard,
            instances::Release::Pooled => BoundaryAction::Finish,
            instances::Release::Shared => match self.park_after_slice(slot) {
                BoundaryAction::Discard => BoundaryAction::Discard,
                _ => BoundaryAction::Finish,
            },
            instances::Release::Evict => {
                self.discard_instance(slot);
                BoundaryAction::Discard
            }
        }
    }
}
