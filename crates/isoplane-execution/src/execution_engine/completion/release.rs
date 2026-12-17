use crate::execution_engine::*;

/// A dispatch whose books [`InvocationCompletion::detach`] closed.
pub(in crate::execution_engine) struct EndedDispatch {
    /// The dispatch, when it was still active.
    dispatch: Option<InFlight>,
    /// How many dispatches remain on the instance.
    remaining: usize,
    /// Whether the dispatch left guest work behind.
    abandoned_guest_work: bool,
}

impl InvocationCompletion {
    /// The scheduler decides whether a parked instance needs another visit.
    pub(in crate::execution_engine) fn park_after_slice(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) -> BoundaryAction {
        if let Err(refused) = slot.park() {
            self.end_unparkable_instance(slot, entry, refused);
            return BoundaryAction::Discard;
        }
        BoundaryAction::Park
    }

    /// Fails every dispatch in progress on an instance that cannot continue,
    /// then evicts it. An instance with no dispatch in progress and no place
    /// reserved is idle: its pool holds it, and whoever took it from there
    /// ends it.
    pub(in crate::execution_engine) fn fail_instance(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        if self.instances.occupied(slot.id) {
            self.end_instance(slot, reason, status, code);
        }
    }

    /// Ends an instance the executor holds outside its pool, once: its dispatches
    /// in progress fail with `reason`, the starts queued for it are refused,
    /// and it leaves the executor and its pool. A place reserved by a dispatch
    /// that has not queued its start yet stays on the books until that
    /// dispatch finds the instance gone and gives the place up.
    pub(in crate::execution_engine) fn end_instance(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        for dispatch in self.instances.active_dispatch_ids(slot.id) {
            self.fail_dispatch(slot, dispatch, reason, status, code);
            self.detach(slot, dispatch, None);
        }
        self.evict_instance(slot);
    }

    /// Takes an instance with no dispatch left in progress out of the executor
    /// and its pool, refusing the starts still queued for it.
    pub(in crate::execution_engine) fn evict_instance(&self, slot: &Arc<ResidentInstance>) {
        self.refuse_queued_starts(slot.id);
        self.instances.forget(slot);
        self.operations.release_instance(slot.id);
        slot.discard();
    }

    pub(in crate::execution_engine) fn fail_dispatch(
        &self,
        slot: &Arc<ResidentInstance>,
        dispatch: u64,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        let Some(owner) = self.instances.owner(slot.id, dispatch) else {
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

    /// Ends one dispatch's books without releasing the instance: its
    /// response transport, completion event, host state and futures.
    pub(in crate::execution_engine) fn detach(
        &self,
        slot: &Arc<ResidentInstance>,
        did: u64,
        keep: Option<operations::RetainedOperations>,
    ) -> EndedDispatch {
        let _settlement = slot
            .ctx
            .dispatch(did)
            .and_then(|dispatch| dispatch.scope.streams.take_reply())
            .map(|stream| stream.settlement());
        let Removal {
            last_request,
            dispatch: req,
            remaining,
        } = self.instances.remove_active(slot.id, did);
        let _completion = req.as_ref().map(|owner| owner.completion.settlement());
        slot.ctx.end_dispatch(did);
        let mut abandoned_guest_work = false;
        if let Some(r) = &req {
            if last_request {
                self.instances.last_request_ended(slot);
            }
            if did != crate::execution_engine::operations::INSTANCE_WORK {
                r.completion.donate_to(&slot.ctx.background);
                abandoned_guest_work = self.operations.finish(slot.id, did, keep).abandoned;
            }
            #[cfg(any(test, feature = "test-util"))]
            {
                if let Some(outcome) = r.completion.outcome() {
                    *self
                        .metrics
                        .dispatch_outcomes
                        .lock()
                        .entry(outcome)
                        .or_default() += 1;
                }
                if let Some(total_wall_ns) = r.completion.total_wall_ns() {
                    self.metrics.dispatch_us.record(total_wall_ns / 1_000);
                }
            }
        }
        EndedDispatch {
            dispatch: req,
            remaining,
            abandoned_guest_work,
        }
    }

    /// Ends a dispatch and, once none remain on the instance, releases the
    /// instance with disposition `d`. A disposition that loses the instance
    /// fails the dispatches still in progress on it.
    pub(in crate::execution_engine) fn finish_and_release(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        d: crate::execution_engine::completion::disposition::Disposition,
    ) -> BoundaryAction {
        self.release(slot, entry, did, d, None)
    }

    pub(super) fn release(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        d: super::disposition::Disposition,
        keep: Option<operations::RetainedOperations>,
    ) -> BoundaryAction {
        let shared = self.instances.placement(entry);
        let EndedDispatch {
            dispatch: _ended,
            remaining,
            abandoned_guest_work,
        } = self.detach(slot, did, keep);
        let d = if abandoned_guest_work || (remaining == 0 && slot.is_retiring()) {
            evict()
        } else {
            d
        };
        let keeps_instance = d.is_warm();
        if remaining == 0 && keeps_instance {
            self.operations.release_idle(slot.id);
            self.instances.release_to_pool(entry, slot);
            drop(shared);
            if slot.state() == LifecycleTier::Discarded {
                return BoundaryAction::Discard;
            }
            self.instances.watch_idle_timers(slot, entry);
            return BoundaryAction::Finish;
        }
        drop(shared);
        if remaining > 0 {
            if keeps_instance {
                return match self.park_after_slice(slot, entry) {
                    BoundaryAction::Discard => BoundaryAction::Discard,
                    _ => BoundaryAction::Finish,
                };
            }
            for dispatch in self.instances.active_dispatch_ids(slot.id) {
                self.fail_dispatch(
                    slot,
                    dispatch,
                    TerminalReason::InstanceDiscarded,
                    503,
                    "instance_discarded",
                );
                self.detach(slot, dispatch, None);
            }
        }

        self.evict_instance(slot);
        BoundaryAction::Discard
    }
}
