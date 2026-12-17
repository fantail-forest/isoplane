use crate::execution_engine::*;

impl ExecutionEngine {
    /// Counts and reports a lifecycle transition a slot refused.
    pub(in crate::execution_engine) fn note_refused_transition(
        &self,
        tenant: &str,
        refused: TransitionError,
    ) {
        self.metrics
            .refused_transitions
            .fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            cell = %self.cfg.name, tenant, instance = %refused.instance,
            from = %refused.from, to = %refused.to,
            "an instance refused a lifecycle transition"
        );
    }

    /// Returns an instance to its pool warm. An instance the pool could not
    /// park was discarded there, so the executor lets go of it as well.
    pub(in crate::execution_engine) fn release_to_pool(
        &self,
        entry: &Registration,
        slot: &Arc<ResidentInstance>,
    ) {
        if let Err(refused) = entry.pool.release(slot.clone(), warm()) {
            self.note_refused_transition(&entry.lease.owner, refused);
        }
        if slot.state() == LifecycleTier::Discarded {
            self.rt.futures.release_instance(slot.id);
            self.instances.forget(slot);
        }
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
        self.note_refused_transition(&entry.lease.owner, refused);
        self.end_instance(
            slot,
            TerminalReason::InstanceDiscarded,
            503,
            "instance_discarded",
        );
    }

    /// Refuses every start queued for an instance that has ended, each
    /// giving up the place it held there. A queued start is otherwise begun
    /// by a wake, and an ended instance is not woken again.
    pub(in crate::execution_engine) fn refuse_queued_starts(&self, instance: InstanceId) {
        for (queued, job) in self.instances.starts.remove(&instance).unwrap_or_default() {
            let owner = job.completion.clone();
            self.waited_for_thread(&owner, queued.elapsed());
            owner.in_scope(|| self.refuse_joined_start(instance, job));
        }
    }

    /// Answers a dispatch that reserved a place on an instance which ended
    /// before the dispatch began there, and gives the place up.
    pub(in crate::execution_engine) fn refuse_joined_start(
        &self,
        instance: InstanceId,
        job: UnstartedInvocation,
    ) {
        self.instances.release_reservation(instance);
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

    /// Finalizes only the owner whose slice unwound. Pointer identity
    /// also protects a reused slot when callers repeat dispatch identifiers.
    pub(in crate::execution_engine) fn answer_after_panic(
        &self,
        holding: Option<Arc<InvocationCompletion>>,
    ) {
        let Some(owner) = holding else {
            return;
        };
        let _response_settlement;
        let _completion = owner.settlement();
        let Some(id) = owner.instance() else {
            return;
        };
        // One acquisition for the check and the take: `(true, None)` is our
        // own entry already answered, which still needs removing.
        let did = owner.dispatch_id();
        let (mine, tx) = self
            .instances
            .with_active_mut(id, did, |a| {
                if Arc::ptr_eq(&a.completion, &owner) {
                    (true, a.responder.take())
                } else {
                    (false, None)
                }
            })
            .unwrap_or((false, None));
        if !mine {
            return;
        }
        _response_settlement = self.instances.resident(id).and_then(|slot| {
            let stream = slot
                .ctx
                .dispatch(did)
                .and_then(|dispatch| dispatch.scope.streams.take_reply());
            slot.ctx.end_dispatch(did);
            stream.map(|stream| {
                stream.fail("host_panic".into());
                stream.settlement()
            })
        });
        self.rt.futures.end_dispatch(id, did);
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
            slot.discard();
            self.instances.forget(&slot);
        }
        self.rt.futures.release_instance(id);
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
        let Some(active) = self.instances.remove_active(slot.id, dispatch).dispatch else {
            return;
        };
        let owner = active.completion;
        owner.select(reason, status);
        let stream = slot
            .ctx
            .dispatch(dispatch)
            .and_then(|state| state.scope.streams.take_reply());
        let _response = stream.as_ref().map(|stream| stream.clone().settlement());
        let _completion = owner.settlement();
        if let Some(stream) = stream {
            stream.fail(code.into());
        }
        if let Some(state) = slot.ctx.dispatch(dispatch) {
            state.request_cancellation();
        }
        slot.ctx.end_dispatch(dispatch);
        self.rt.futures.end_dispatch(slot.id, dispatch);
        if let Some(sender) = active.responder {
            owner.answer(&sender, owner.failure_result(status, code));
        }
    }
}

impl UnstartedInvocation {
    /// Called outside the queue lock with an already accepted owner.
    pub(in crate::execution_engine) fn finish_unstarted(
        self,
        cause: isoplane_contracts::dispatch::Refusal,
    ) {
        use isoplane_contracts::dispatch::Refusal;
        let (reason, status) = match cause {
            Refusal::Cancelled => (TerminalReason::RequestCancelled, 499),
            Refusal::Expired => (TerminalReason::Expired, 503),
            Refusal::Overloaded => (TerminalReason::Shed, 503),
            _ => (TerminalReason::Stopped, 503),
        };
        self.finish_without_entry(reason, status);
    }

    fn finish_without_entry(self, reason: TerminalReason, status: u16) {
        drop(self.provisional);
        drop(self.upload);
        drop(self.stream);
        self.completion.select(reason, status);
        self.completion.finish();
        let reply = match reason {
            TerminalReason::Shed => InvocationReply::shed(self.rec.dispatch_id),
            TerminalReason::InstanceCapacityUnavailable
            | TerminalReason::MemoryCapacityUnavailable => {
                let mut reply = self.completion.failure_result(status, reason.label());
                reply.headers = InvocationReply::retry_headers();
                reply
            }
            _ => self.completion.failure_result(status, reason.label()),
        };
        self.completion.answer(&self.responder, reply);
    }
}

impl UnstartedInvocation {
    pub(in crate::execution_engine) fn fail_placement(self, failure: PlacementError) {
        let (reason, status) = match failure {
            PlacementError::Cancelled => (TerminalReason::RequestCancelled, 499),
            PlacementError::Expired => (TerminalReason::Expired, 503),
            PlacementError::Selection(isoplane_contracts::lifecycle::LifecycleError::Stale) => {
                (TerminalReason::InstanceDiscarded, 503)
            }
            PlacementError::Selection(_) => (TerminalReason::AcquisitionFailed, 500),
            PlacementError::HostPanic => (TerminalReason::HostPanic, 500),
            PlacementError::Stopped => (TerminalReason::Stopped, 503),
            PlacementError::Pressure => (TerminalReason::MemoryCapacityUnavailable, 503),
            PlacementError::Busy => (TerminalReason::InstanceCapacityUnavailable, 503),
            PlacementError::Activation(error) | PlacementError::Acquisition(error) => {
                self.completion.record_acquisition_error(&error);
                (TerminalReason::AcquisitionFailed, 500)
            }
        };
        self.finish_without_entry(reason, status);
    }
}

impl InvocationCompletion {
    pub(in crate::execution_engine) fn refused_entry(
        &self,
        engine: &Arc<ExecutionEngine>,
        slot: &Arc<ResidentInstance>,
    ) {
        self.select(TerminalReason::EntryRefused, 503);
        engine.respond(
            slot,
            self.dispatch_id(),
            self.failure_result(503, "instance busy"),
        );
        engine.finish_and_release(slot, &self.entry, self.dispatch_id(), evict());
    }
}
