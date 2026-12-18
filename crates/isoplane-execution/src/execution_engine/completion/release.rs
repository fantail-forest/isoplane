use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::Completion;

use super::{BoundaryAction, InvocationCompletion, TerminalReason};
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
        self.end_instance(
            slot,
            TerminalReason::InstanceDiscarded,
            503,
            "instance_discarded",
        );
        BoundaryAction::Discard
    }

    /// Ends an instance the executor holds outside its pool, once: its dispatches
    /// in progress fail with `reason`, the starts queued for it are refused,
    /// and it leaves the executor and its pool. A place reserved by a dispatch
    /// that has not queued its start yet stays on the books until that
    /// dispatch finds the instance gone and gives the place up.
    pub(in crate::execution_engine) fn end_instance(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        for dispatch in slot.active_dispatch_ids() {
            self.fail_dispatch(slot, dispatch, reason, status, code);
            self.detach(slot, dispatch);
        }
        self.evict_instance(slot);
    }

    /// Takes an instance with no dispatch left in progress out of the executor
    /// and its pool, refusing the starts still queued for it.
    pub(in crate::execution_engine) fn evict_instance(&self, slot: &SettlementLease<'_>) {
        slot.evict(|job, joined| {
            Self::end_queued_start(job, joined, TerminalReason::EntryRefused, 503)
        });
    }

    pub(super) fn fail_dispatch(
        &self,
        slot: &SettlementLease<'_>,
        dispatch: u64,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        let Some(owner) = slot.owner(dispatch) else {
            return;
        };
        owner.select(reason, status);
        let result = owner.result(
            status,
            vec![],
            code.as_bytes().to_vec(),
            Completion::Trapped,
            Some(code.into()),
        );
        self.respond(slot, dispatch, result);
    }

    /// Teardown of an instance already chosen for disposal needs no
    /// coordination with the warm pool.
    pub(super) fn detach(&self, slot: &SettlementLease<'_>, did: u64) {
        let removal = slot.detach(did);
        drop(self.close_scope(slot, did, removal, None));
    }

    fn close_scope(
        &self,
        slot: &SettlementLease<'_>,
        did: u64,
        removal: Removal,
        keep: Option<operations::RetainedOperations>,
    ) -> EndedDispatch {
        let _settlement = slot
            .scopes()
            .dispatch(did)
            .and_then(|dispatch| dispatch.scope.take_reply())
            .map(|stream| stream.settlement());
        let req = removal.dispatch;
        let _completion = req.as_ref().map(|owner| owner.owner().settlement());
        slot.scopes().end_dispatch(did);
        let mut abandoned_guest_work = false;
        if let Some(r) = &req {
            if did != crate::execution_engine::operations::INSTANCE_WORK {
                r.owner().donate_to(slot.background());
                abandoned_guest_work = self.operations.finish(slot.id(), did, keep).abandoned;
            }
        }
        if removal.remaining == 0 {
            self.operations.release_idle(slot.id());
        }
        EndedDispatch {
            _terminal: _completion,
            _stream: _settlement,
            _dispatch: req,
            abandoned: abandoned_guest_work,
        }
    }

    /// Close one dispatch. If its store is lost, settle the other owners
    /// before releasing the terminal, stream and capacity guards.
    pub(in crate::execution_engine) fn finish_and_release(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
        entry: &Arc<Registration>,
        did: u64,
        reuse: Reuse,
    ) -> BoundaryAction {
        self.release(slot, entry, did, reuse, None)
    }

    pub(super) fn release(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
        entry: &Arc<Registration>,
        did: u64,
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
                self.end_instance(
                    slot,
                    TerminalReason::InstanceDiscarded,
                    503,
                    "instance_discarded",
                );
                BoundaryAction::Discard
            }
        }
    }
}
