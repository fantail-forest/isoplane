use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::Completion;

use super::{
    disposition::{evict, warm},
    BoundaryAction, InvocationCompletion, InvocationOwner, TerminalReason,
};
use crate::execution_engine::{
    admission::request::InvocationReply,
    instances::{self, resident::ResidentInstance},
    lifecycle::Registration,
    state::ReadyWork,
};

impl InvocationCompletion {
    /// Subscribe after the dispatch becomes visible. The callback can fire
    /// immediately if the client left during placement. It owns no store,
    /// request slot or scheduler reference.
    pub(in crate::execution_engine) fn before_start(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        owner: &InvocationOwner,
    ) -> Option<BoundaryAction> {
        let did = owner.dispatch_id();
        let dispatch = slot.scopes().dispatch(did)?;
        let stream = dispatch.scope.reply_for(owner.accounting.invocation()?)?;
        let completion = Arc::downgrade(self);
        let instance = Arc::downgrade(slot);
        let response = Arc::downgrade(&stream);
        let active = Arc::downgrade(&dispatch);
        stream.on_end_requested(Box::new(move || {
            let (Some(completion), Some(slot), Some(stream), Some(dispatch)) = (
                completion.upgrade(),
                instance.upgrade(),
                response.upgrade(),
                active.upgrade(),
            ) else {
                return;
            };
            if stream.is_cancelled() || stream.failure().is_some() {
                dispatch.request_cancellation();
                completion.arm_grace(&slot, did);
            }
            completion.wake.wake(ReadyWork::Dispatch {
                instance: slot.id(),
                dispatch: did,
            });
        }));
        drop(dispatch);
        self.end_stream_at_boundary(slot, owner.registration(), did, None)
    }

    /// Settle any pending disconnects before selecting a delivery. An
    /// instance can lose its last owner while those events are handled.
    pub(in crate::execution_engine) fn check_parked(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
    ) -> bool {
        let Some(entry) = self.instances.active_registration(slot.id()) else {
            return false;
        };
        if self.kill_after_grace(slot, &entry) {
            return false;
        }
        for dispatch in self.instances.active_dispatch_ids(slot.id()) {
            if self
                .end_stream_at_boundary(slot, &entry, dispatch, None)
                .is_some()
                && !self.instances.occupied(slot.id())
            {
                return false;
            }
        }
        true
    }

    /// Ends the dispatch and, when retaining its instance, hands remaining
    /// futures to the separately budgeted instance work.
    pub(in crate::execution_engine) fn finish_request(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        d: crate::execution_engine::completion::disposition::Disposition,
    ) -> BoundaryAction {
        if !d.is_warm() {
            return self.finish_and_release(slot, entry, did, d);
        }
        if let Some(request) = slot.scopes().dispatch(did) {
            request.scope.close_upload();
        }
        let work = self.operations.survivors(slot.id(), did);
        // With no work to transfer, the instance still goes through
        // ordinary release, including any refused transition.
        if work.is_empty() {
            return self.finish_and_release(slot, entry, did, d);
        }
        match slot.background().retain(work) {
            Ok(keep) => self.release(slot, entry, did, d, Some(keep)),
            Err(_) => self.finish_and_release(slot, entry, did, evict()),
        }
    }

    pub(in crate::execution_engine) fn respond(
        &self,
        slot: &Arc<ResidentInstance>,
        did: u64,
        result: InvocationReply,
    ) {
        let Some(owner) = self.instances.owner(slot.id(), did) else {
            return;
        };
        owner.select_result(&result);
        let stream = slot
            .scopes()
            .dispatch(did)
            .and_then(|dispatch| dispatch.scope.reply_for(owner.accounting.invocation()?));
        if let Some(stream) = stream {
            if stream.has_started() {
                if let Some(error) = &result.trap {
                    stream.fail(error.clone());
                } else {
                    stream.finish();
                }
            }
        }
        if let instances::ResponseClaim::Open(sender) =
            self.instances.claim_response(slot.id(), &owner)
        {
            owner.answer(&sender, result);
        }
    }

    /// Answers a dispatch whose response the front end has ended: its client
    /// went away, its transport failed, or it sent a head that has no body.
    /// A bodyless response settles successfully without cancelling guest work.
    /// Transport failure or requester loss asks the guest to stop within grace.
    /// Return the action only if the stream settled the dispatch.
    pub(super) fn end_stream_at_boundary(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        completion: Option<Completion>,
    ) -> Option<BoundaryAction> {
        let owner = self.instances.owner(slot.id(), did)?;
        let dispatch = slot.scopes().dispatch(did)?;
        let stream = dispatch.scope.reply_for(owner.accounting.invocation()?)?;
        let failure = stream.failure();
        let ended_by_client = stream.is_cancelled() || failure.is_some();
        let head = if ended_by_client {
            None
        } else {
            let head = stream.no_body_head()?;
            // A trap in the same slice is the dispatch's outcome, not the head.
            if completion.is_some_and(|completion| {
                !matches!(completion, Completion::Done | Completion::Parked)
            }) {
                return None;
            }
            Some(head)
        };
        if self.instances.has_responder(slot.id(), did) {
            let result = match head {
                Some(isoplane_contracts::streams::ReplyHead { status, headers }) => {
                    owner.result(status, headers, vec![], Completion::Done, None)
                }
                None => {
                    let status = if failure.is_some() { 502 } else { 499 };
                    let terminal = if failure.is_some() {
                        TerminalReason::TransportFailure
                    } else {
                        TerminalReason::RequestCancelled
                    };
                    owner.select(terminal, status);
                    let reason = failure.unwrap_or_else(|| "request_cancelled".into());
                    owner.result(status, vec![], vec![], Completion::Trapped, Some(reason))
                }
            };
            self.respond(slot, did, result);
            // The response is final: the front end sends it now, whatever the
            // guest does next.
            drop(stream.clone().settlement());
        }
        if !ended_by_client {
            return None;
        }
        dispatch.request_cancellation();
        // The guest may be parked with nothing else to wake it, and no slice
        // is running, so the request reaches it now rather than at the end of
        // a slice.
        dispatch.deliver_cancellation();
        drop(dispatch);
        match completion {
            Some(Completion::Done | Completion::Cancelled | Completion::Failed) => {
                Some(self.finish_request(slot, entry, did, warm()))
            }
            Some(Completion::Parked) | None => {
                self.arm_grace(slot, did);
                None
            }
            Some(Completion::Trapped | Completion::BudgetKill | Completion::BudgetExit) => None,
        }
    }
}
