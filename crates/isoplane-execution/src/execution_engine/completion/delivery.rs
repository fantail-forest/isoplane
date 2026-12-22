use isoplane_contracts::identity::DispatchId;
use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::{Completion, ReplyEnd, ReplyOutput};

use super::{
    BoundaryAction, InvocationCompletion, InvocationOwner, InvocationReply, TerminalReason,
};
use crate::execution_engine::{instances::Reuse, state::SettlementLease};

impl InvocationCompletion {
    /// Subscribe after the dispatch becomes visible. The callback can fire
    /// immediately if the client left during placement. It owns no store,
    /// request slot or scheduler reference.
    pub(in crate::execution_engine) fn before_start(
        &self,
        slot: &SettlementLease<'_>,
        owner: &Arc<InvocationOwner>,
    ) -> Option<BoundaryAction> {
        let did = owner.dispatch_id();
        let dispatch = slot.scopes().dispatch(did)?;
        let stream = dispatch.reply_for(owner.accounting.invocation()?)?;
        let cancellation = Arc::downgrade(&self.cancellation);
        let target = slot.grace_target(owner);
        let active = Arc::downgrade(&dispatch);
        stream.on_end_requested(Box::new(move |reason| {
            let (Some(cancellation), Some(dispatch)) = (cancellation.upgrade(), active.upgrade())
            else {
                return;
            };
            if reason.cancels_dispatch() {
                dispatch.request_cancellation();
                cancellation.arm(&target);
            }
            if let Some(work) = target.ready() {
                cancellation.wake.wake(work);
            }
        }));
        drop(dispatch);
        self.end_stream_at_boundary(slot, did, None)
    }

    /// Settle any pending disconnects before selecting a delivery. An
    /// instance can lose its last owner while those events are handled.
    pub(in crate::execution_engine) fn check_parked(&self, slot: &SettlementLease<'_>) -> bool {
        let active = slot.active_dispatch_ids();
        if active.is_empty() || self.kill_after_grace(slot) {
            return false;
        }
        for dispatch in active {
            if self.end_stream_at_boundary(slot, dispatch, None).is_some() && !slot.occupied() {
                return false;
            }
        }
        true
    }

    /// Ends the dispatch and, when retaining its instance, hands remaining
    /// futures to the separately budgeted instance work.
    pub(super) fn finish_request(
        &self,
        slot: &SettlementLease<'_>,
        owner: &InvocationOwner,
    ) -> BoundaryAction {
        let entry = owner.registration();
        let did = owner.dispatch_id();
        if let Some(request) = slot.scopes().dispatch(did) {
            request.close_upload();
        }
        let work = self.operations.survivors(owner.operations(slot.id()));
        // With no work to transfer, the instance still goes through
        // ordinary release, including any refused transition.
        if work.is_empty() {
            return self.finish_and_release(slot, entry, did, Reuse::Eligible);
        }
        match slot.background().retain(work) {
            Ok(keep) => self.release(slot, entry, did, Reuse::Eligible, Some(keep)),
            Err(_) => self.finish_and_release(slot, entry, did, Reuse::Retire),
        }
    }

    /// Answers a dispatch whose response the front end has ended: its client
    /// went away, its transport failed, or it sent a head that has no body.
    /// A bodyless response settles successfully without cancelling guest work.
    /// Transport failure or requester loss asks the guest to stop within grace.
    /// Return the action only if the stream settled the dispatch.
    pub(super) fn end_stream_at_boundary(
        &self,
        slot: &SettlementLease<'_>,
        did: DispatchId,
        completion: Option<Completion>,
    ) -> Option<BoundaryAction> {
        let owner = slot.owner(did)?;
        let dispatch = slot.scopes().dispatch(did)?;
        let stream = dispatch.reply_for(owner.accounting.invocation()?)?;
        let end = stream.requested_end()?;
        let cancel = end.cancels_dispatch();
        // A trap in the same slice takes precedence over a provisional head.
        if !cancel
            && completion.is_some_and(|completion| {
                !matches!(completion, Completion::Done | Completion::Parked)
            })
        {
            return None;
        }
        if slot.has_responder(did) {
            let result = match end {
                ReplyEnd::Suppressed(head) => owner.guest_reply(head, bytes::Bytes::new()),
                ReplyEnd::Disconnected => {
                    owner.select(TerminalReason::RequestCancelled, 499);
                    owner.result(499, Completion::Trapped, Some("request_cancelled".into()))
                }
                ReplyEnd::Failed(error) => {
                    owner.select(TerminalReason::TransportFailure, 502);
                    owner.result(502, Completion::Trapped, Some(error))
                }
            };
            owner.respond(slot, result);
            // The front end may send the settled reply while guest cleanup continues.
            drop(stream.settlement());
        }
        if !cancel {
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
                Some(self.finish_request(slot, &owner))
            }
            Some(Completion::Parked) | None => {
                self.cancellation.arm(&slot.grace_target(&owner));
                None
            }
            Some(Completion::Trapped | Completion::BudgetKill | Completion::BudgetExit) => None,
        }
    }
}

impl InvocationOwner {
    /// Only a completed guest supplies its own fields, including on a guest 5xx.
    fn guest_reply(
        &self,
        head: isoplane_contracts::streams::ReplyHead,
        body: bytes::Bytes,
    ) -> InvocationReply {
        InvocationReply {
            headers: head.headers,
            body,
            ..self.result(head.status, Completion::Done, None)
        }
    }

    /// Buffered calls take the available bytes. With a live transport an
    /// open stream owns its own handoff and keeps the dispatch parked.
    pub(super) fn deliver_output(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
        output: ReplyOutput,
    ) -> bool {
        let (streaming, head, body) = match output {
            ReplyOutput::Empty => (
                false,
                isoplane_contracts::streams::ReplyHead {
                    status: 204,
                    headers: Vec::new(),
                },
                bytes::Bytes::new(),
            ),
            ReplyOutput::Buffered(head, body) => (false, head, body),
            ReplyOutput::Streaming(None) => return true,
            ReplyOutput::Streaming(Some((head, body))) => (true, head, body),
        };
        self.respond(slot, self.guest_reply(head, body));
        streaming
    }

    /// Use the owner selected by this turn. Consuming the responder
    /// requires the same owner to still be attached to the instance.
    pub(super) fn respond(self: &Arc<Self>, slot: &SettlementLease<'_>, result: InvocationReply) {
        self.select_result(&result);
        let stream = slot
            .scopes()
            .dispatch(self.dispatch_id())
            .and_then(|dispatch| dispatch.reply_for(self.accounting.invocation()?));
        let stream = stream.filter(|stream| stream.has_started());
        // Record a failure before settlement can make a bodyless reply
        // final. Only the successful end belongs to the reply handoff.
        let end = match (stream, &result.trap) {
            (Some(stream), Some(error)) => {
                stream.fail(error.clone());
                None
            }
            (stream, _) => stream,
        };
        if let Some(sender) = slot.claim_response(self) {
            self.handoff(super::ReplyHandoff::new(sender, result, end));
        }
    }
}
