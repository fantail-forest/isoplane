use crate::execution_engine::*;

impl ExecutionEngine {
    /// Ends the dispatch and, when retaining its instance, hands remaining
    /// futures to the separately budgeted instance work.
    pub(in crate::execution_engine) fn finish_with_instance_work_handover(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        d: crate::execution_engine::completion::disposition::Disposition,
    ) -> bool {
        if d.is_warm() {
            self.end_request_body(slot, did);
            self.rt.futures.hand_to_instance(slot.id, did);
        }
        self.finish_and_release(slot, entry, did, d)
    }

    /// The response is complete, so the request is over: a read of its body
    /// still pending can never be answered with data, and is failed so the
    /// code waiting on it can finish.
    fn end_request_body(&self, slot: &ResidentInstance, did: u64) {
        for read in self
            .rt
            .futures
            .pending_of_dispatch(slot.id, did, "req_body_read")
        {
            self.rt.settle_future(
                read,
                isoplane_contracts::guest::result::ResultRecord::Err(
                    isoplane_contracts::guest::result::FutureError::Cancelled,
                ),
            );
        }
    }

    pub(in crate::execution_engine) fn respond(
        &self,
        slot: &Arc<ResidentInstance>,
        did: u64,
        result: InvocationReply,
    ) {
        self.instances.with_active(slot.id, did, |dispatch| {
            dispatch.completion.select_result(&result)
        });
        let stream = slot
            .ctx
            .dispatch(did)
            .and_then(|dispatch| dispatch.scope.streams.reply());
        if let Some(stream) = stream {
            if stream.has_started() {
                if let Some(error) = &result.trap {
                    stream.fail(error.clone());
                } else {
                    stream.finish();
                }
            }
        }
        let response = self
            .instances
            .with_active_mut(slot.id, did, |dispatch| {
                dispatch
                    .responder
                    .take()
                    .map(|sender| (dispatch.completion.clone(), sender))
            })
            .flatten();
        if let Some((owner, sender)) = response {
            owner.answer(&sender, result);
        }
    }

    /// Answers a dispatch whose response the front end has ended: its client
    /// went away, its transport failed, or it sent a head that has no body.
    /// A bodyless response settles successfully without cancelling guest work.
    /// Transport failure or requester loss asks the guest to stop within grace.
    /// Returns true when the dispatch has ended.
    pub(in crate::execution_engine) fn end_stream_at_boundary(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        completion: Option<Completion>,
    ) -> bool {
        let Some(owner) = self
            .instances
            .with_active(slot.id, did, |dispatch| dispatch.completion.clone())
        else {
            return false;
        };
        let Some(dispatch) = slot.ctx.dispatch(did) else {
            return false;
        };
        let Some(stream) = dispatch.scope.streams.reply() else {
            return false;
        };
        let failure = stream.failure();
        let ended_by_client = stream.is_cancelled() || failure.is_some();
        let head = if ended_by_client {
            None
        } else {
            let Some(head) = stream.no_body_head() else {
                return false;
            };
            // A trap in the same slice is the dispatch's outcome, not the head.
            if completion.is_some_and(|completion| {
                !matches!(completion, Completion::Done | Completion::Parked)
            }) {
                return false;
            }
            Some(head)
        };
        let unanswered = self
            .instances
            .with_active(slot.id, did, |active| active.responder.is_some())
            .unwrap_or(false);
        if unanswered {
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
            return false;
        }
        dispatch.request_cancellation();
        // The guest may be parked with nothing else to wake it, and no slice
        // is running, so the request reaches it now rather than at the end of
        // a slice.
        if let Some(cancel) = dispatch.take_undelivered_cancellation() {
            self.rt.settle_future(
                cancel,
                isoplane_contracts::guest::result::ResultRecord::Err(
                    isoplane_contracts::guest::result::FutureError::Cancelled,
                ),
            );
        }
        drop(dispatch);
        match completion {
            Some(Completion::Done | Completion::Cancelled | Completion::Failed) => {
                self.finish_with_instance_work_handover(slot, entry, did, warm())
            }
            Some(Completion::Parked) | None => {
                self.arm_grace(slot, did);
                false
            }
            Some(Completion::Trapped | Completion::BudgetKill | Completion::BudgetExit) => false,
        }
    }
}
