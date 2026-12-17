use crate::execution_engine::*;

/// A dispatch whose books [`ExecutionEngine::end_dispatch_books`] closed.
struct EndedDispatch {
    /// The dispatch, when it was still active.
    dispatch: Option<InFlight>,
    /// How many dispatches remain on the instance.
    remaining: usize,
    /// Whether the dispatch left guest work behind.
    abandoned_guest_work: bool,
}

impl ExecutionEngine {
    pub(in crate::execution_engine) fn run_dispatch(self: &Arc<Self>, job: AcceptedInvocation) {
        let owner = job.completion.clone();
        owner.in_scope(|| self.run_owned_dispatch(job));
    }

    fn run_owned_dispatch(self: &Arc<Self>, job: AcceptedInvocation) {
        IN_FLIGHT.replace(Some(Arc::downgrade(&job.completion)));
        let did = job.rec.dispatch_id;
        let entry = job.completion.entry.clone();
        if let Some(cause) = job.completion.pre_entry_refusal() {
            job.finish_unstarted(cause);
            return;
        }

        let t0 = Instant::now();
        let (idle, held) = match self.instances.place(&entry) {
            instances::Placement::Acquire { idle, held } => (idle, held),
            instances::Placement::Joined(slot) => {
                self.start_shared(&slot, &entry, job);
                return;
            }
        };
        let acquired = tracing::info_span!("acquire").in_scope(|| match &job.target {
            ReplyChannel::Handler { .. } => self.instances.acquire_handler(self, &entry, idle),
        });
        let (slot, src) = match acquired {
            Ok(v) => v,
            Err(e) => {
                if let instances::Join::Joined(slot) = self.instances.join_shared(&entry, true) {
                    self.start_shared(&slot, &entry, job);
                    return;
                }
                if e.is::<crate::execution_engine::instances::reservations::MemoryCapacityUnavailable>() {
                    self.metrics.memory_refusals.fetch_add(1, Ordering::Relaxed);
                }
                let status = job.completion.acquisition_failed(&e);
                job.completion.finish();
                job.completion.answer(
                    &job.responder,
                    InvocationReply {
                        status,
                        body: if crate::execution_engine::instances::reservations::instance_capacity_exhausted(&e) {
                            b"instance_capacity_unavailable".to_vec()
                        } else if status == 503 {
                            b"memory_capacity_unavailable".to_vec()
                        } else {
                            format!("{e:#}").into_bytes()
                        }
                        .into(),
                        ..InvocationReply::shed(did)
                    },
                );
                return;
            }
        };
        let _execution = slot.lock_execution();
        self.note_acquired(src, t0.elapsed());
        if held && src == AcquireSource::Activated {
            #[cfg(any(test, feature = "test-util"))]
            {
                self.metrics
                    .activations_for_holds
                    .fetch_add(1, Ordering::Relaxed);
                entry.meters.record_activation_for_hold();
            }
            job.completion.activated_for_hold();
        }
        self.begin_dispatch(&slot, &entry, job, src);
    }

    fn start_shared(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        job: AcceptedInvocation,
    ) {
        match slot.try_lock_execution() {
            Some(_execution) => self.begin_dispatch(slot, entry, job, AcquireSource::Shared),
            None => {
                self.instances
                    .starts
                    .upsert(slot.id, |starts| starts.push_back((Instant::now(), job)));
                self.queue_wake(slot.clone());
            }
        }
    }

    /// Begins a dispatch on `slot` and runs its first slice; the caller holds
    /// the instance's execution lock. A dispatch that joined an instance
    /// already running others ([`AcquireSource::Shared`]) holds a reserved
    /// place there until now.
    fn begin_dispatch(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        job: AcceptedInvocation,
        src: AcquireSource,
    ) {
        let did = job.rec.dispatch_id;
        let joined = src == AcquireSource::Shared;
        if joined && !slot.state().is_resident() {
            self.refuse_joined_start(slot.id, job);
            self.refuse_queued_starts(slot.id);
            return;
        }
        let refusal = job.completion.pre_entry_refusal();
        if refusal.is_some() || (joined && !slot.has_memory_for_join()) {
            let shared = entry.shared.lock();
            if !joined || self.instances.release_reservation(slot.id) == 0 {
                if slot.is_retiring() {
                    drop(shared);
                    self.evict_instance(slot);
                } else {
                    self.release_to_pool(entry, slot);
                    drop(shared);
                    if slot.state() != LifecycleTier::Discarded {
                        self.watch_idle_timers(slot, entry);
                    }
                }
            }
            if let Some(cause) = refusal {
                job.finish_unstarted(cause);
            } else {
                self.queue_dispatch(Box::new(job));
            }
            return;
        }
        if joined {
            self.note_acquired(AcquireSource::Shared, Duration::ZERO);
        }
        let acquired = src.label();
        job.completion.acquired(slot.id, acquired);
        let budget = SliceBudget {
            occupancy_ms: job.rec.occupancy_budget_ms,
            slice_wall_ms_cap: self.cfg.slice_wall_ms_cap,
            // Later slices carry what earlier ones spent, so the budget binds
            // the dispatch rather than each wake.
            spent_ns: 0,
        };
        // The cancellation future is allocated before the guest is entered,
        // because the epoch callback that completes it runs with the guest on
        // the stack.
        let mut job = job;
        job.rec.cancel_future = self
            .rt
            .futures
            .alloc_cancellation(slot.id, job.rec.dispatch_id);

        self.instances.insert_active(
            slot.id,
            InFlight {
                dispatch_id: job.rec.dispatch_id,
                module: job.module.clone(),
                route: job.target.route(),

                grace_deadline: None,
                responder: Some(job.responder),
                completion: job.completion.clone(),
            },
            joined,
        );
        // Offered only once the dispatch is tracked: a dispatch that tried to
        // join before then would find the instance idle and drop it. A local
        // debugger instance runs initialization inside its one dispatch, and
        // accepts no other.
        if matches!(job.target, ReplyChannel::Handler { .. }) && entry.debug_occupancy_ms.is_none()
        {
            self.instances.share(entry, slot);
        }

        slot.record_dispatch(&job.rec);
        #[cfg(any(test, feature = "test-util"))]
        if matches!(job.rec.kind, DispatchKind::Http(_)) {
            entry.meters.record_dispatch();
        }
        self.metrics.dispatches.fetch_add(1, Ordering::Relaxed);

        let dispatch = slot
            .ctx
            .start_dispatch(crate::execution_engine::now_ms(), job.rec.dispatch_id);
        let observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
            job.completion.clone();
        dispatch.reactor_attribution.set(Some(&observer));
        dispatch.set_cancel_future(job.rec.cancel_future);
        if let isoplane_contracts::guest::invocation::DispatchKind::Http(_) = &job.rec.kind {
            dispatch
                .scope
                .streams
                .attach_upload(job.upload.clone().unwrap_or_else(|| {
                    isoplane_sandbox::wasm_sandbox::streams::UploadReader::new(None, false)
                }));
        }

        if let Some(stream) = &job.stream {
            dispatch.scope.streams.attach_reply(stream.clone());
            let executor = Arc::downgrade(self);
            let owner = Arc::downgrade(slot);
            let cancelled = Arc::downgrade(&dispatch);
            let response = Arc::downgrade(stream);
            let did = job.rec.dispatch_id;
            stream.on_end_requested(Box::new(move || {
                if let (Some(executor), Some(slot), Some(response)) =
                    (executor.upgrade(), owner.upgrade(), response.upgrade())
                {
                    if response.is_cancelled() || response.failure().is_some() {
                        if let Some(dispatch) = cancelled.upgrade() {
                            dispatch.request_cancellation();
                        }
                        executor.arm_grace(&slot, did);
                    }
                    executor.queue_wake(slot);
                }
            }));
        }
        drop(dispatch);

        if self.end_stream_at_boundary(slot, entry, did, None) {
            return;
        }

        let outcome = {
            let guard = match slot.store.reserve() {
                Ok(g) => g,
                Err(_) => {
                    job.completion.select(TerminalReason::EntryRefused, 503);
                    let _completion = job.completion.settlement();
                    self.respond(
                        slot,
                        did,
                        InvocationReply {
                            body: bytes::Bytes::from_static(b"instance busy"),
                            ..InvocationReply::shed(did)
                        },
                    );
                    let _settlement = slot
                        .ctx
                        .dispatch(did)
                        .and_then(|dispatch| dispatch.scope.streams.take_reply())
                        .map(|stream| stream.settlement());
                    slot.ctx.end_dispatch(did);
                    self.rt.futures.end_dispatch(slot.id, did);
                    self.instances.remove_active(slot.id, did);
                    return;
                }
            };
            job.completion.begin_slice();
            let out = tracing::info_span!("guest_slice").in_scope(|| {
                self.scheduler
                    .enter(guard, GuestCall::Start(&job.rec), budget)
            });
            job.completion.add_slice(&out);
            entry.meters.record_occupancy(&out);
            if slot.state() != LifecycleTier::Discarded {
                self.retire_past_memory_limit(slot, entry, slot.store.memory_len());
            }
            out
        };

        // A completion that landed while the dispatch was Hot waited on the
        // reentrancy rule; hand the instance to the wake lane for it.
        if !self.settle(slot, entry, did, outcome, &job.completion) {
            self.queue_wake(slot.clone());
        }
    }

    /// The metrics for how a dispatch got its instance.
    fn note_acquired(&self, src: AcquireSource, took: Duration) {
        match src {
            AcquireSource::WarmParked => {}
            AcquireSource::Activated => {
                self.metrics.activation_us.record(took.as_micros() as u64);
                #[cfg(any(test, feature = "test-util"))]
                self.metrics
                    .served_activated
                    .fetch_add(1, Ordering::Relaxed);
            }
            AcquireSource::Shared => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.served_shared.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(in crate::execution_engine) fn queue_wake(&self, slot: Arc<ResidentInstance>) {
        self.scheduler.push_wake(WakeItem { slot });
    }

    /// Runs one guest slice, then returns remaining work to the queue.
    pub(in crate::execution_engine) fn run_reserved_wake(
        self: &Arc<Self>,
        wake: crate::execution_engine::instances::resident::WakeReservation,
    ) {
        let slot = wake.slot.clone();
        let queue = self.scheduler.clone();
        let Some(_execution) = slot.claim_wake(move || queue.push_reserved(wake)) else {
            return;
        };
        self.visit_wake(&slot);
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn run_queued_wake(self: &Arc<Self>, slot: &ResidentInstance) {
        assert_eq!(
            self.scheduler.depth(),
            1,
            "expected one queued notification"
        );
        let Visit::Wake(wake) = self.scheduler.pop(0).expect("queued notification") else {
            panic!("expected wake");
        };
        assert_eq!(wake.slot.id, slot.id);
        self.run_reserved_wake(wake);
        self.scheduler.job_done(0);
    }

    fn visit_wake(self: &Arc<Self>, slot: &Arc<ResidentInstance>) {
        if self
            .instances
            .first_active(slot.id, |active| active.completion.entry.clone())
            .is_some_and(|entry| self.kill_after_grace(slot, &entry))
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
        let Some((queued, job)) = self
            .instances
            .starts
            .with_mut_or_remove(&slot.id, VecDeque::pop_front, VecDeque::is_empty)
            .flatten()
        else {
            return false;
        };
        let owner = job.completion.clone();
        self.waited_for_thread(&owner, queued.elapsed());
        IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
        let entry = owner.entry.clone();
        owner.in_scope(|| self.begin_dispatch(slot, &entry, job, AcquireSource::Shared));
        true
    }

    pub(in crate::execution_engine) fn has_starts(&self, instance: InstanceId) -> bool {
        self.instances.starts.contains_key(&instance)
    }

    /// Runs the instance's ready slices; true when none remain.
    fn run_woken(self: &Arc<Self>, slot: &Arc<ResidentInstance>) -> bool {
        let slot = slot.clone();
        let Some(entry) = self
            .instances
            .first_active(slot.id, |dispatch| dispatch.completion.entry.clone())
        else {
            return true;
        };
        if self.kill_after_grace(&slot, &entry) {
            return true;
        }
        for dispatch in self.instances.active_dispatch_ids(slot.id) {
            if self.end_stream_at_boundary(&slot, &entry, dispatch, None)
                && !self.instances.active.contains_key(&slot.id)
            {
                return true;
            }
        }

        loop {
            // The instance is entered before the result is taken out, so a
            // result is never pulled with nowhere to deliver it. A busy
            // instance drains the result itself when its call returns.
            let guard = match slot.store.reserve() {
                Ok(g) => g,
                Err(EnterError::Busy) => return true,
                Err(EnterError::NotResident(_)) => {
                    self.fail_instance(
                        &slot,
                        TerminalReason::EntryRefused,
                        503,
                        "instance_unavailable",
                    );
                    return true;
                }
            };
            let Some(ready) = self.rt.futures.take_ready(slot.id) else {
                // The first wake's loop drained every completion it can run.
                return true;
            };
            let Some(owner) = self
                .instances
                .with_active(slot.id, ready.dispatch, |dispatch| {
                    dispatch.completion.clone()
                })
            else {
                tracing::debug!(instance = %slot.id, dispatch = ready.dispatch,
                    "dropped a result for a dispatch that has ended");
                continue;
            };
            IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
            return owner.in_scope(|| self.run_woken_slice(&slot, &entry, guard, ready, &owner));
        }
    }

    /// Delivers one ready result in a slice of its dispatch. Returns true when
    /// the instance takes no more wakes in this loop.
    fn run_woken_slice(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        guard: SlicePermit<'_>,
        ready: crate::execution_engine::operations::Ready,
        owner: &Arc<InvocationCompletion>,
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
            self.scheduler.enter(
                guard,
                GuestCall::Resume {
                    dispatch: ready.dispatch,
                    operation: ready.future,
                    result: &ready.result,
                },
                budget,
            )
        });
        owner.add_slice(&outcome);
        entry.meters.record_occupancy(&outcome);
        if slot.state() != LifecycleTier::Discarded {
            self.retire_past_memory_limit(slot, entry, slot.store.memory_len());
        }

        self.settle(slot, entry, ready.dispatch, outcome, owner)
    }

    /// Returns true when the instance takes no more wakes in this loop.
    fn settle(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        out: SliceReport,
        owner: &Arc<InvocationCompletion>,
    ) -> bool {
        self.arm_grace(slot, did);
        // A latched trap becomes a trap here, before the guest proceeds as
        // though the import had succeeded. An exit is left alone: its
        // latched code is almost always a poisoned import the guest ignored
        // on its way out, and its slot is consistent.
        let latched = slot.ctx.take_trap();
        let mut latched_msg = None;
        // What the response boundary below is told the slice did. A latched
        // trap has already cost the slice its instance, so a response the
        // front end ended cannot finish the dispatch as though it remained.
        let slice_completion = match latched {
            Some(code)
                if matches!(
                    out.completion,
                    Completion::Done
                        | Completion::Cancelled
                        | Completion::Failed
                        | Completion::Parked
                ) =>
            {
                owner.host_trap(code);
                latched_msg = Some(format!("{code:?}"));
                Completion::Trapped
            }
            _ => out.completion,
        };

        let closed_response = slot
            .ctx
            .dispatch(did)
            .filter(|dispatch| dispatch.scope.streams.reply().is_some())
            .and_then(|_| slot.ctx.platform.responses.lock().finished_stream(did));
        let completion = if slice_completion == Completion::Cancelled
            && !slot
                .ctx
                .dispatch(did)
                .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            Completion::Failed
        } else if slice_completion == Completion::Parked && closed_response.is_some() {
            Completion::Done
        } else {
            slice_completion
        };

        let (module, route) = self
            .instances
            .with_active(slot.id, did, |req| (req.module.clone(), req.route.clone()))
            .unwrap_or_else(|| (entry.activator.module().clone(), String::new()));
        let breaker_key = BreakerKey { module, route };
        if self.end_stream_at_boundary(slot, entry, did, Some(slice_completion)) {
            return true;
        }

        if out.completion == Completion::Parked
            && !matches!(completion, Completion::Trapped | Completion::BudgetKill)
            && slot
                .ctx
                .dispatch(did)
                .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return self.park_after_slice(slot, entry);
        }

        match completion {
            Completion::Parked => self.park_after_slice(slot, entry),
            Completion::Cancelled | Completion::Failed => {
                let (status, reason) = if completion == Completion::Cancelled {
                    (499, "request_cancelled")
                } else {
                    (500, "request_failed")
                };
                let result = owner.result(status, vec![], vec![], completion, Some(reason.into()));
                self.respond(slot, did, result);
                self.finish_with_instance_work_handover(slot, entry, did, warm())
            }
            Completion::Done => {
                // Open response handles retain the active dispatch. A streaming
                // caller consumes the transport; buffered callers keep their
                // existing snapshot reply semantics.
                let response_handle = match out.status {
                    PollStatus::Done { response } if response != 0 => Some(response),
                    _ => closed_response,
                };
                let streams = slot
                    .ctx
                    .dispatch(did)
                    .is_some_and(|dispatch| dispatch.scope.streams.reply().is_some());
                let mut responses = slot.ctx.platform.responses.lock();
                let streaming_open = response_handle
                    .and_then(|h| responses.get(h))
                    .is_some_and(|r| r.head.streaming && !r.finished);
                let reply = (!streaming_open || !streams).then(|| {
                    response_handle
                        .and_then(|handle| {
                            if streaming_open {
                                let response = responses.get(handle)?;
                                return Some((
                                    response.head.status,
                                    response.head.headers.clone(),
                                    response.body().into(),
                                ));
                            }
                            let body = responses.take_body(handle)?;
                            let response = responses.take(handle)?;
                            Some((response.head.status, response.head.headers, body))
                        })
                        .unwrap_or((204, vec![], bytes::Bytes::new()))
                });
                drop(responses);
                if let Some((status, headers, body)) = reply {
                    self.respond(
                        slot,
                        did,
                        owner.result(status, headers, body, completion, None),
                    );
                }

                match decide(completion, streaming_open) {
                    DispatchEnd::RetainedForStreaming => self.park_after_slice(slot, entry),
                    DispatchEnd::Disposed(d) => {
                        self.breaker.record_success(&breaker_key);
                        self.finish_with_instance_work_handover(slot, entry, did, d)
                    }
                    DispatchEnd::Parked => self.park_after_slice(slot, entry),
                }
            }
            // The dispatch still fails with `budget_exceeded`, but nothing was
            // killed: the instance stays warm, and the breaker records neither
            // a kill nor a success, since an exit is the budget working as
            // designed.
            Completion::BudgetExit => {
                let overage = out.overage_ns;
                #[cfg(any(test, feature = "test-util"))]
                {
                    entry.meters.record_grace_end(
                        isoplane_sandbox::wasm_sandbox::GraceEnd::Exited,
                        overage,
                    );
                    self.metrics.budget_exits.fetch_add(1, Ordering::Relaxed);
                    self.metrics
                        .overage_ns
                        .fetch_add(overage, Ordering::Relaxed);
                }
                tracing::info!(
                    tenant = %entry.tenant, instance = %slot.id,
                    overage_us = overage / 1_000,
                    "budget exit: dispatch returned inside its grace window"
                );
                let msg = format!(
                    "budget_exceeded: occupancy budget elapsed; the dispatch returned inside its \
                     grace window and used {:.3} ms of overage",
                    overage as f64 / 1e6
                );
                let result =
                    owner.result(503, vec![], msg.clone().into_bytes(), completion, Some(msg));
                self.respond(slot, did, result);
                match decide(completion, false) {
                    DispatchEnd::Disposed(d) => {
                        self.finish_with_instance_work_handover(slot, entry, did, d)
                    }
                    DispatchEnd::Parked | DispatchEnd::RetainedForStreaming => {
                        self.park_after_slice(slot, entry)
                    }
                }
            }
            Completion::Trapped | Completion::BudgetKill => {
                let killed = completion == Completion::BudgetKill;
                if killed {
                    #[cfg(any(test, feature = "test-util"))]
                    {
                        entry.meters.record_grace_end(
                            isoplane_sandbox::wasm_sandbox::GraceEnd::Killed,
                            out.overage_ns,
                        );
                        self.metrics.budget_kills.fetch_add(1, Ordering::Relaxed);
                        self.metrics
                            .overage_ns
                            .fetch_add(out.overage_ns, Ordering::Relaxed);
                    }
                    self.breaker
                        .record_kill(&breaker_key, crate::execution_engine::now_ms());
                } else {
                    // A kill is not also a trap.
                    self.metrics.traps.fetch_add(1, Ordering::Relaxed);
                }
                // Refuses entry from here; `finish_and_release` settles the
                // pool's books.
                slot.discard();
                let msg = out
                    .trap
                    .as_ref()
                    .map(|t| format!("{}: {}", t.kind.tenant_code(), t.message))
                    .or_else(|| latched_msg.map(|c| format!("capability_violation: {c}")))
                    .unwrap_or_else(|| "trap".into());
                let status = if killed { 503 } else { 500 };
                let result = owner.result(
                    status,
                    vec![],
                    msg.clone().into_bytes(),
                    completion,
                    Some(msg),
                );
                self.respond(slot, did, result);
                self.finish_and_release(slot, entry, did, evict())
            }
        }
    }

    /// Retires an instance whose linear memory has passed its memory limit.
    /// Memory never shrinks, so the instance would stay past it: it takes no
    /// new dispatches, finishes those it has, and is then discarded, so the
    /// next dispatch gets a fresh instance from the template.
    pub(in crate::execution_engine) fn retire_past_memory_limit(
        &self,
        slot: &Arc<ResidentInstance>,
        entry: &Registration,
        memory_bytes: usize,
    ) {
        let limit = slot.ctx.platform.limits.instance_memory_max;
        if memory_bytes as u64 <= limit || !slot.retire() {
            return;
        }
        #[cfg(any(test, feature = "test-util"))]
        self.metrics
            .memory_limit_retirements
            .fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            tenant = %entry.tenant, instance = %slot.id,
            memory_mib = memory_bytes >> 20, limit_mib = limit >> 20,
            "instance passed its memory limit: retiring it once its dispatches finish"
        );
    }

    /// Records how long a slice of `owner` waited for its instance's thread
    /// after it was ready to run.
    pub(in crate::execution_engine) fn waited_for_thread(
        &self,
        owner: &InvocationCompletion,
        waited: Duration,
    ) {
        owner.add_thread_wait(waited);
    }

    /// Ends the dispatch and, when retaining its instance, hands remaining
    /// futures to the separately budgeted instance work.
    fn finish_with_instance_work_handover(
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

    /// The instance parks between slices. Returns whether the wake loop is
    /// done with it.
    fn park_after_slice(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) -> bool {
        if let Err(refused) = slot.park() {
            self.end_unparkable_instance(slot, entry, refused);
            return true;
        }
        // A completion that landed while Hot is drained now.
        !self.has_runnable(slot)
    }

    /// Whether a request has a result it can run now.
    pub(in crate::execution_engine) fn has_runnable(&self, slot: &ResidentInstance) -> bool {
        self.rt.futures.has_runnable(slot.id)
    }

    fn respond(&self, slot: &Arc<ResidentInstance>, did: u64, result: InvocationReply) {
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
    fn end_stream_at_boundary(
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

    /// Starts the grace of a dispatch whose cancellation has been requested,
    /// once: when it runs out, a wake finds the dispatch and kills it if it
    /// is still in progress.
    pub(in crate::execution_engine) fn arm_grace(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        did: u64,
    ) {
        if !slot
            .ctx
            .dispatch(did)
            .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return;
        }
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.cfg.cancellation_grace_ms);
        if !self.instances.start_grace(slot.id, did, deadline) {
            return;
        }
        let executor = Arc::downgrade(self);
        let watched = Arc::downgrade(slot);
        self.rt.reactor.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let (Some(executor), Some(slot)) = (executor.upgrade(), watched.upgrade()) else {
                return;
            };
            if executor
                .instances
                .with_active(slot.id, did, |_| ())
                .is_some()
            {
                executor.queue_wake(slot);
            }
        });
    }

    /// Kills the dispatches whose grace has run out, evicting the instance
    /// and failing every other dispatch on it. Returns true if it did.
    fn kill_after_grace(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) -> bool {
        let now = tokio::time::Instant::now();
        let (expired, others): (Vec<_>, Vec<_>) = self
            .instances
            .active
            .with(&slot.id, |active| {
                active
                    .iter()
                    .map(|dispatch| {
                        let expired = dispatch.grace_deadline.is_some_and(|at| at <= now);
                        (dispatch.dispatch_id, expired)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
            .into_iter()
            .partition(|(_, expired)| *expired);
        let Some(((last, _), expired)) = expired.split_last() else {
            return false;
        };
        tracing::warn!(
            tenant = %entry.tenant, instance = %slot.id,
            dispatches = ?expired.iter().map(|(id, _)| *id).chain([*last]).collect::<Vec<_>>(),
            grace_ms = self.cfg.cancellation_grace_ms,
            "dispatch still in progress after the grace for its cancellation: killing its instance"
        );
        for (dispatch, _) in others {
            self.fail_dispatch(
                slot,
                dispatch,
                TerminalReason::InstanceDiscarded,
                503,
                "instance_discarded",
            );
            self.end_dispatch_books(slot, dispatch);
        }
        for &(dispatch, _) in expired {
            self.fail_grace_expired(slot, dispatch);
            self.end_dispatch_books(slot, dispatch);
        }
        self.fail_grace_expired(slot, *last);
        slot.discard();
        self.finish_and_release(slot, entry, *last, evict());
        true
    }

    fn fail_grace_expired(&self, slot: &Arc<ResidentInstance>, dispatch: u64) {
        if let Some(key) = self
            .instances
            .with_active(slot.id, dispatch, |active| BreakerKey {
                module: active.module.clone(),
                route: active.route.clone(),
            })
        {
            self.breaker
                .record_kill(&key, crate::execution_engine::now_ms());
        }
        #[cfg(any(test, feature = "test-util"))]
        self.metrics
            .cancellation_grace_kills
            .fetch_add(1, Ordering::Relaxed);
        self.fail_dispatch(
            slot,
            dispatch,
            TerminalReason::CancellationGraceExpired,
            503,
            "cancellation_grace_expired",
        );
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
        if self.instances.active.contains_key(&slot.id) {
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
            self.end_dispatch_books(slot, dispatch);
        }
        self.evict_instance(slot);
    }

    /// Takes an instance with no dispatch left in progress out of the executor
    /// and its pool, refusing the starts still queued for it.
    fn evict_instance(&self, slot: &Arc<ResidentInstance>) {
        self.refuse_queued_starts(slot.id);
        self.instances.forget(slot);
        self.rt.futures.release_instance(slot.id);
        slot.discard();
    }

    fn fail_dispatch(
        &self,
        slot: &Arc<ResidentInstance>,
        dispatch: u64,
        reason: TerminalReason,
        status: u16,
        code: &'static str,
    ) {
        let Some(owner) = self
            .instances
            .with_active(slot.id, dispatch, |active| active.completion.clone())
        else {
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
    fn end_dispatch_books(&self, slot: &Arc<ResidentInstance>, did: u64) -> EndedDispatch {
        let _settlement = slot
            .ctx
            .dispatch(did)
            .and_then(|dispatch| dispatch.scope.streams.take_reply())
            .map(|stream| stream.settlement());
        let Removal {
            dispatch: req,
            remaining,
        } = self.instances.remove_active(slot.id, did);
        let _completion = req.as_ref().map(|owner| owner.completion.settlement());
        slot.ctx.end_dispatch(did);
        let mut abandoned_guest_work = false;
        if let Some(r) = &req {
            if r.completion.is_http {
                slot.ctx
                    .background
                    .request_finished(Duration::from_millis(self.cfg.background_idle_limit_ms));
            }
            if did != crate::execution_engine::operations::INSTANCE_WORK {
                r.completion.donate_to(&slot.ctx.background);
                abandoned_guest_work = self.rt.futures.end_dispatch(slot.id, did);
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
    /// fails the dispatches still in progress on it. Returns true: the wake
    /// loop is done with the instance.
    pub(in crate::execution_engine) fn finish_and_release(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        did: u64,
        d: crate::execution_engine::completion::disposition::Disposition,
    ) -> bool {
        let shared = entry.shared.lock();
        let EndedDispatch {
            dispatch: _ended,
            remaining,
            abandoned_guest_work,
        } = self.end_dispatch_books(slot, did);
        let d = if abandoned_guest_work || (remaining == 0 && slot.is_retiring()) {
            evict()
        } else {
            d
        };
        let keeps_instance = d.is_warm();
        if remaining == 0 && keeps_instance {
            self.rt.futures.release_idle(slot.id);
            self.release_to_pool(entry, slot);
            drop(shared);
            if slot.state() == LifecycleTier::Discarded {
                self.instances.forget(slot);
            } else {
                self.watch_idle_timers(slot, entry);
                self.schedule_remaining(slot);
            }
            return true;
        }
        drop(shared);
        if remaining > 0 {
            if keeps_instance {
                return self.park_after_slice(slot, entry);
            }
            for dispatch in self.instances.active_dispatch_ids(slot.id) {
                self.fail_dispatch(
                    slot,
                    dispatch,
                    TerminalReason::InstanceDiscarded,
                    503,
                    "instance_discarded",
                );
                self.end_dispatch_books(slot, dispatch);
            }
        }

        self.evict_instance(slot);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
    use crate::fakes::{FakeBehaviour, Step};
    use isoplane_test_support::wait_for;
    use std::collections::BTreeMap;

    type Answer = std::sync::mpsc::Receiver<InvocationReply>;

    fn job(
        executor: &Arc<ExecutionEngine>,
        module: &Revision,
        did: u64,
        stream: Option<Arc<isoplane_sandbox::wasm_sandbox::streams::ReplyStream>>,
    ) -> (AcceptedInvocation, Answer, Arc<InvocationCompletion>) {
        let rec = http(did);
        let owner = executor.completion_owner(module, &rec).expect("owner");
        let (sender, response) = std::sync::mpsc::sync_channel(1);
        let job = AcceptedInvocation {
            module: module.clone(),
            target: RequestRoute::Handler { route: "/".into() }.into(),
            rec,
            responder: sender.into(),
            stream,
            upload: None,
            completion: owner.clone(),
        };
        (job, response, owner)
    }

    /// Runs a dispatch to its park, has its requester leave before any
    /// response headers, and runs the wake that tells the guest.
    fn wake_after_the_requester_leaves(
        executor: &Arc<ExecutionEngine>,
        module: &Revision,
    ) -> (Arc<ResidentInstance>, Answer) {
        use futures::FutureExt;
        let stream = isoplane_sandbox::wasm_sandbox::streams::ReplyStream::new(1);
        let (job, response, owner) = job(executor, module, 1, Some(stream.clone()));
        executor.run_dispatch(job);
        let slot = executor
            .slot(owner.instance().expect("instance acquired"))
            .expect("resident");
        assert_eq!(slot.state(), LifecycleTier::Parked, "the dispatch parked");
        assert!(
            stream.exchange().now_or_never().is_none(),
            "no response headers exist for the requester to receive"
        );
        assert!(stream.is_cancelled(), "the requester left before headers");
        let Visit::Wake(wake) = executor
            .scheduler
            .pop(0)
            .expect("the departure wakes the instance")
        else {
            panic!("wake expected")
        };
        executor.run_reserved_wake(wake);
        (slot, response)
    }

    #[test]
    fn a_trap_in_the_slice_that_stops_for_a_departed_requester_discards_the_instance_once() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("departed-requester-trap")
        });
        let module = app(
            &executor,
            "departed-requester-trap",
            FakeBehaviour::program([
                Step::Park { imports: vec![] },
                // Told its requester has gone, the guest answers, and calls
                // an import the host does not offer on its way.
                Step::RespondLeaving {
                    imports: vec![("not_an_import", 0)],
                },
            ]),
        );
        let (slot, response) = wake_after_the_requester_leaves(&executor, &module);

        assert_eq!(
            response
                .try_recv()
                .expect("the requester is answered")
                .status,
            499,
            "the departed requester is answered for its own departure"
        );
        assert_eq!(
            slot.state(),
            LifecycleTier::Discarded,
            "an instance whose slice latched a trap is not kept"
        );
        assert!(
            executor.slot(slot.id).is_none(),
            "the discarded instance leaves the executor"
        );
        assert_eq!(executor.idle_instances(&module), Some(0), "and its pool");
        assert_eq!(
            executor.futures().live_futures(),
            0,
            "nothing of the dispatch outlives it"
        );
        assert_eq!(executor.metrics().traps, 1, "the trap is counted");
        assert_eq!(
            executor.metrics().refused_transitions,
            0,
            "nothing tried to park the discarded instance"
        );
        executor.shutdown();
        assert_eq!(
            *executor.metrics_raw().dispatch_outcomes.lock(),
            BTreeMap::from([(("request_cancelled", 499), 1)]),
            "the requester's departure ended the one dispatch before the trap"
        );
    }

    #[test]
    fn a_guest_that_answers_a_departed_requester_keeps_its_instance() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("departed-requester-answer")
        });
        let module = app(
            &executor,
            "departed-requester-answer",
            FakeBehaviour {
                response_streaming: true,
                ..FakeBehaviour::program([
                    Step::Park { imports: vec![] },
                    Step::Done {
                        status: 499,
                        body: b"cancelled".to_vec(),
                    },
                ])
            },
        );
        let (slot, response) = wake_after_the_requester_leaves(&executor, &module);

        assert_eq!(
            response
                .try_recv()
                .expect("the requester is answered")
                .status,
            499,
            "the departed requester is answered for its own departure"
        );
        assert_eq!(
            slot.state(),
            LifecycleTier::Parked,
            "the instance did nothing wrong and stays"
        );
        assert_eq!(
            executor.idle_instances(&module),
            Some(1),
            "and serves the next dispatch"
        );
        assert_eq!(executor.metrics().traps, 0, "no trap is counted");
        assert_eq!(executor.futures().live_futures(), 0);
        executor.shutdown();
        assert_eq!(
            *executor.metrics_raw().dispatch_outcomes.lock(),
            BTreeMap::from([(("request_cancelled", 499), 1)]),
            "one completion for the one dispatch"
        );
    }

    /// Runs a dispatch on its own thread up to the slice `entered` reports,
    /// which stays open until the test lets go of the step's `release`.
    fn hold_the_last_slice(
        executor: &Arc<ExecutionEngine>,
        module: &Revision,
        did: u64,
        entered: &std::sync::mpsc::Receiver<()>,
    ) -> (std::thread::JoinHandle<()>, Arc<ResidentInstance>, Answer) {
        let (job, response, owner) = job(executor, module, did, None);
        let running = {
            let executor = executor.clone();
            let subscriber = tracing::dispatcher::get_default(Clone::clone);
            std::thread::spawn(move || {
                tracing::dispatcher::with_default(&subscriber, || executor.run_dispatch(job))
            })
        };
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the slice must start");
        let slot = executor
            .slot(owner.instance().expect("instance acquired"))
            .expect("resident");
        (running, slot, response)
    }

    /// Holds a dispatch's last slice open while `discard` ends its instance
    /// from outside, then lets the slice return.
    fn discard_during_the_last_slice(
        executor: &Arc<ExecutionEngine>,
        module: &Revision,
        did: u64,
        entered: &std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    ) -> (Arc<ResidentInstance>, InvocationReply) {
        let (running, slot, response) = hold_the_last_slice(executor, module, did, entered);
        slot.discard();
        drop(release);
        running.join().expect("the worker must not panic");
        let result = response.try_recv().expect("the dispatch is answered");
        (slot, result)
    }

    /// Asserts that a dispatch which never began on its instance was told the
    /// instance is gone.
    fn assert_refused_for_a_discarded_instance(response: &Answer, did: u64) {
        let refused = response
            .try_recv()
            .unwrap_or_else(|_| panic!("dispatch {did} must be answered"));
        assert_eq!(
            (refused.status, refused.body.as_ref()),
            (503, b"instance_discarded".as_slice()),
            "dispatch {did} is refused for the instance it could not start on"
        );
    }

    /// Asserts that nothing of an ended instance remains in the executor or its
    /// pool.
    fn assert_instance_fully_released(
        executor: &Arc<ExecutionEngine>,
        module: &Revision,
        slot: &Arc<ResidentInstance>,
    ) {
        assert!(
            !executor.instances.active.contains_key(&slot.id),
            "no dispatch or reserved place stays on the lost instance"
        );
        assert!(
            !executor.has_starts(slot.id),
            "no start stays queued for it"
        );
        assert!(
            executor.slot(slot.id).is_none(),
            "the discarded instance leaves the executor"
        );
        assert_eq!(executor.idle_instances(module), Some(0), "and its pool");
        assert_eq!(executor.futures().live_futures(), 0);
    }

    #[test]
    fn joins_queued_behind_the_last_slice_of_a_discarded_instance_are_all_refused() {
        use crate::execution_engine::scheduling::workers::worker_tests::manifest;
        use crate::fakes::FakeActivator;
        let events = crate::test_events::Events::new("discarded-with-joins");
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            instances_per_application: 1,
            ..crate::fakes::execution_config("discarded-with-joins")
        });
        let (step, entered, release) = hold();
        let module = Revision::new(events.app(), "v1");
        // One instance at most, so the second join queues behind the first
        // rather than activating an instance of its own.
        let manifest = manifest("discarded-with-joins");

        executor
            .register_module(
                "acme",
                Arc::new(FakeActivator::named(
                    module.clone(),
                    FakeBehaviour::program([step]),
                )),
                manifest,
            )
            .expect("register");

        let (running, slot, last) = hold_the_last_slice(&executor, &module, 1, &entered);
        let joins = [2, 3].map(|did| {
            let (job, response, _) = job(&executor, &module, did, None);
            executor.run_dispatch(job);
            (did, response)
        });
        assert_eq!(
            executor.instances.starts.with(&slot.id, VecDeque::len),
            Some(2),
            "both joins wait on the instance for its running slice"
        );
        slot.discard();
        drop(release);
        running.join().expect("the worker must not panic");

        assert_eq!(
            last.try_recv().expect("the dispatch is answered").status,
            200,
            "the finished dispatch keeps its answer"
        );
        for (did, response) in &joins {
            assert_refused_for_a_discarded_instance(response, *did);
        }
        assert_eq!(
            executor.metrics().refused_transitions,
            1,
            "the refused park is counted once"
        );
        assert_instance_fully_released(&executor, &module, &slot);
        executor.run_queued_wake(&slot);
        assert_instance_fully_released(&executor, &module, &slot);
        executor.shutdown();
        let mut outcomes: Vec<_> = events
            .records()
            .iter()
            .map(|record| record["outcome"].as_str().expect("outcome").to_owned())
            .collect();
        outcomes.sort();
        assert_eq!(
            outcomes,
            ["instance_discarded", "instance_discarded", "success"],
            "each dispatch completes exactly once"
        );
    }

    #[test]
    fn pressure_returns_unstarted_joins_in_order_only_when_the_queue_can_hold_them() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            instances_per_application: 1,
            queue_depth_per_worker: 2,
            ..crate::fakes::execution_config("reclaim-starts")
        });
        let (step, entered, release) = hold();
        let module = app(&executor, "reclaim-starts", FakeBehaviour::program([step]));
        let (running, slot, first) = hold_the_last_slice(&executor, &module, 1, &entered);
        let joined = [2, 3].map(|id| {
            let (job, answer, _) = job(&executor, &module, id, None);
            executor.run_dispatch(job);
            answer
        });
        assert!(executor.reclamation_candidates().is_empty());
        drop(release);
        running.join().expect("the first request finishes");
        assert_eq!(first.try_recv().unwrap().status, 200);
        let candidate = executor
            .reclamation_candidates()
            .pop()
            .expect("two unstarted joins");
        let (extra, _, _) = job(&executor, &module, 4, None);
        assert!(executor.scheduler.push_dispatch(Box::new(extra)).is_ok());
        assert!(!executor.reclaim_candidate(candidate));
        assert_eq!(
            executor.instances.starts.with(&slot.id, VecDeque::len),
            Some(2)
        );
        // Hold the queued wake while taking the extra dispatch out of the queue.
        let wake = match executor.scheduler.pop(0) {
            Some(Visit::Wake(wake)) => Some(wake),
            Some(Visit::Dispatch(_)) => None,
            None => panic!("expected work"),
        };
        if wake.is_some() {
            assert!(matches!(
                executor.scheduler.pop(0),
                Some(Visit::Dispatch(_))
            ));
        }
        assert!(executor.reclaim_candidate(candidate));
        assert_eq!(slot.state(), LifecycleTier::Discarded);
        drop(wake);
        for (id, answer) in [2, 3].into_iter().zip(joined) {
            let queued = loop {
                match executor.scheduler.pop(0).unwrap() {
                    Visit::Dispatch(job) => break job,
                    Visit::Wake(wake) => executor.run_reserved_wake(wake),
                }
            };
            assert_eq!(queued.rec.dispatch_id, id);
            executor.run_dispatch(*queued);
            assert_eq!(answer.try_recv().unwrap().status, 200);
        }
        executor.shutdown();
    }

    #[test]
    fn starts_queued_after_their_instance_ended_are_all_refused_by_its_next_wake() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("late-joins")
        });
        let (step, entered, release) = hold();
        let module = app(&executor, "late-joins", FakeBehaviour::program([step]));
        let entry = executor.lifecycle.modules.read()[&module].clone();

        let (running, slot, last) = hold_the_last_slice(&executor, &module, 1, &entered);
        let late = [2, 3].map(|did| {
            assert!(
                matches!(
                    executor.instances.join_shared(&entry, true),
                    instances::Join::Joined(joined) if joined.id == slot.id
                ),
                "dispatch {did} reserves a place on the running instance"
            );
            let (job, response, _) = job(&executor, &module, did, None);
            (did, job, response)
        });
        slot.discard();
        drop(release);
        running.join().expect("the worker must not panic");
        assert_eq!(
            last.try_recv().expect("the dispatch is answered").status,
            200,
            "the finished dispatch keeps its answer"
        );
        assert!(
            executor.slot(slot.id).is_none(),
            "the instance does not wait for the places still reserved on it"
        );

        // Both starts find the instance busy, as they would behind the slice
        // that ended it, and so share one wake.
        let answers = {
            let _execution = slot.lock_execution();
            late.map(|(did, job, response)| {
                executor.start_shared(&slot, &entry, job);
                (did, response)
            })
        };
        executor.run_queued_wake(&slot);
        for (did, response) in &answers {
            assert_refused_for_a_discarded_instance(response, *did);
        }
        assert_instance_fully_released(&executor, &module, &slot);
        executor.shutdown();
    }

    fn hold() -> (
        Step,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, started) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        let step = Step::Hold {
            entered,
            release: Arc::new(Mutex::new(held)),
        };
        (step, started, release)
    }

    #[test]
    fn an_instance_discarded_during_its_last_slice_is_not_pooled() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("discarded-mid-slice")
        });
        let (step, entered, release) = hold();
        let module = app(
            &executor,
            "discarded-mid-slice",
            FakeBehaviour::program([step]),
        );
        let (slot, result) =
            discard_during_the_last_slice(&executor, &module, 1, &entered, release);

        assert_eq!(result.status, 200, "the finished dispatch keeps its answer");
        assert_eq!(
            slot.state(),
            LifecycleTier::Discarded,
            "the returning slice must not revive the instance"
        );
        assert_eq!(
            executor.metrics().refused_transitions,
            1,
            "the refused park is counted"
        );
        assert_eq!(
            executor.idle_instances(&module),
            Some(0),
            "a discarded instance is not offered to the next dispatch"
        );
        assert!(
            executor.slot(slot.id).is_none(),
            "the discarded instance leaves the executor"
        );
        assert_eq!(executor.futures().live_futures(), 0);
        executor.shutdown();
        assert_eq!(
            *executor.metrics_raw().dispatch_outcomes.lock(),
            BTreeMap::from([(("success", 200), 1)]),
            "one completion for the one dispatch"
        );
    }

    #[test]
    fn a_refused_park_fails_the_dispatches_still_on_the_instance() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("refused-park")
        });
        let (step, entered, release) = hold();
        let module = app(
            &executor,
            "refused-park",
            FakeBehaviour::program([
                Step::Park {
                    imports: vec![("clock_deadline_in", 600_000)],
                },
                step,
            ]),
        );
        let (waiting, waiting_response, waiting_owner) = job(&executor, &module, 1, None);
        executor.run_dispatch(waiting);
        let (slot, result) =
            discard_during_the_last_slice(&executor, &module, 2, &entered, release);
        assert_eq!(
            waiting_owner.instance(),
            Some(slot.id),
            "both dispatches must share the instance"
        );

        assert_eq!(result.status, 200, "the finished dispatch keeps its answer");
        let failed = waiting_response
            .try_recv()
            .expect("the waiting dispatch is answered");
        assert_eq!(
            (failed.status, failed.trap.as_deref()),
            (503, Some("instance_discarded")),
            "a dispatch waiting on the lost instance fails with it"
        );
        assert_eq!(
            executor.metrics().refused_transitions,
            1,
            "the refused park is counted once"
        );
        assert!(
            !executor.instances.active.contains_key(&slot.id),
            "no dispatch stays on the lost instance"
        );
        assert!(
            executor.slot(slot.id).is_none(),
            "the discarded instance leaves the executor"
        );
        assert_eq!(executor.futures().live_futures(), 0);
        executor.shutdown();
        assert_eq!(
            *executor.metrics_raw().dispatch_outcomes.lock(),
            BTreeMap::from([(("instance_discarded", 503), 1), (("success", 200), 1)]),
            "each dispatch completes exactly once"
        );
    }

    #[test]
    fn queued_instances_are_joined_only_when_activation_cannot_serve() {
        use crate::execution_engine::scheduling::workers::worker_tests::manifest;
        use crate::fakes::FakeActivator;
        for limit in [1, 2] {
            let executor = executor(ExecutionConfig {
                exec_threads: 0,
                instances_per_application: limit,
                ..crate::fakes::execution_config("join-fallback")
            });
            let module = Revision::new("join-fallback", "v1");
            let manifest = manifest("join-fallback");

            executor
                .register_module(
                    "tenant",
                    Arc::new(FakeActivator::named(
                        module.clone(),
                        FakeBehaviour::program([
                            Step::Park {
                                imports: vec![("clock_deadline_in", 600_000)],
                            },
                            Step::Done {
                                status: 200,
                                body: vec![],
                            },
                        ]),
                    )),
                    manifest,
                )
                .expect("register");
            let make_job = |did| {
                let rec = http(did);
                let completion = executor.completion_owner(&module, &rec).expect("owner");
                let (sender, response) = std::sync::mpsc::sync_channel(1);
                (
                    AcceptedInvocation {
                        module: module.clone(),
                        target: RequestRoute::Handler { route: "/".into() }.into(),
                        rec,
                        responder: sender.into(),
                        stream: None,
                        upload: None,
                        completion: completion.clone(),
                    },
                    response,
                    completion,
                )
            };
            let (first, _first_response, first_owner) = make_job(1);
            executor.run_dispatch(first);
            let slot = executor
                .slot(first_owner.instance().expect("first instance"))
                .expect("resident");
            let future = executor
                .rt
                .futures
                .pending_of_dispatch(slot.id, 1, "clock_deadline_in")[0];
            executor.complete_future(
                future,
                isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
            );
            assert!(executor.has_runnable(&slot));
            let (second, second_response, second_owner) = make_job(2);
            executor.run_dispatch(second);
            if limit == 1 {
                assert_eq!(
                    second_response.try_recv().expect("joined response").status,
                    200
                );
                assert_eq!(second_owner.instance(), Some(slot.id));
            } else {
                assert_ne!(second_owner.instance(), Some(slot.id));
                assert!(second_response.try_recv().is_err(), "fresh instance parked");
            }
            executor.shutdown();
        }
    }

    #[test]
    fn a_queued_join_rechecks_memory_before_starting() {
        let executor = ExecutionEngine::build(
            ExecutionConfig {
                exec_threads: 1,
                ..crate::fakes::execution_config("join-recheck")
            },
            crate::execution_engine::scheduling::workers::worker_tests::services(),
        )
        .expect("executor without workers");
        let wasm = wat::parse_str(
            r#"(module
            (memory (export "memory") 1)
            (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
            (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 1)
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64)
                (drop (memory.grow (i32.const 1))) i64.const 1))"#,
        )
        .expect("memory growth guest");
        let engine = Arc::new(
            isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
                isoplane_sandbox::wasm_sandbox::SandboxProfile {
                    max_instances: 2,
                    max_memory_bytes: 4 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
                    ..Default::default()
                },
            )
            .expect("engine"),
        );
        let module = Revision::new("join-recheck", "v1");
        let mut manifest =
            crate::execution_engine::scheduling::workers::worker_tests::manifest("join-recheck");
        manifest.guest_memory_bytes = Some(
            isoplane_contracts::config::GuestMemoryBytes::new(
                2 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
            )
            .expect("two pages"),
        );
        executor
            .register_module(
                "tenant",
                Arc::new(
                    engine
                        .load_template(&wasm)
                        .map(|template| {
                            crate::execution_engine::SandboxTemplate::new(
                                engine,
                                template,
                                module.clone(),
                            )
                        })
                        .expect("template"),
                ),
                manifest,
            )
            .expect("register");
        let make_job = |did| {
            let rec = http(did);
            let owner = executor
                .completion_owner(&module, &rec)
                .expect("completion");
            let (sender, _) = std::sync::mpsc::sync_channel(1);
            AcceptedInvocation {
                module: module.clone(),
                target: RequestRoute::Handler { route: "/".into() }.into(),
                rec,
                responder: sender.into(),
                stream: None,
                upload: None,
                completion: owner,
            }
        };
        executor.run_dispatch(make_job(1));
        let slot = executor
            .slot(executor.resident_ids()[0])
            .expect("first instance");
        let entry = executor.lifecycle.modules.read()[&module].clone();
        let execution = slot.lock_execution();
        assert!(slot.has_memory_for_join());
        executor.run_dispatch(make_job(2));
        assert!(
            executor.has_starts(slot.id),
            "join waits for the running slice"
        );
        {
            let guard = slot.store.reserve().expect("memory growth slice");
            let result = WasmSandbox::run(
                guard,
                GuestCall::Resume {
                    dispatch: 1,
                    operation: 0,
                    result: &isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
                },
                SliceBudget::default(),
            );
            assert_eq!(result.completion, Completion::Parked);
        }
        assert!(!slot.has_memory_for_join());
        drop(execution);
        executor.run_queued_wake(&slot);
        assert_eq!(
            executor.instances.active_dispatch_ids(slot.id),
            vec![1],
            "the join did not start"
        );
        executor.scheduler.close();
        let mut rerouted = executor.scheduler.drain_stopped();
        assert_eq!(
            rerouted.len(),
            1,
            "the original job returns to admission once"
        );
        let job = rerouted.pop().expect("one rerouted job");
        let owner = job.completion.clone();
        executor.run_dispatch(job);
        assert_ne!(
            owner.instance(),
            Some(slot.id),
            "another instance handles the request"
        );
        assert_eq!(
            executor.metrics().served_shared,
            0,
            "a rerouted reservation is not served"
        );
        executor.finish_and_release(&slot, &entry, 1, warm());
        assert_eq!(
            executor.idle_instances(&module),
            Some(1),
            "the join reservation was released"
        );
        executor.shutdown();
    }

    fn before_starting_worker(name: &str) -> Arc<ExecutionEngine> {
        ExecutionEngine::build(
            ExecutionConfig {
                exec_threads: 1,
                ..crate::fakes::execution_config(name)
            },
            crate::execution_engine::scheduling::workers::worker_tests::services(),
        )
        .expect("executor without worker threads")
    }

    #[test]
    fn a_worker_serves_another_request_while_a_reserved_wake_waits_for_its_instance() {
        // Drive the owning worker on this thread so the one queue lane deterministically
        // gives its worker the contended wake before the unrelated request.
        let executor = before_starting_worker("wake-handoff");
        let module = app(
            &executor,
            "two-completions",
            FakeBehaviour::program([
                Step::Park {
                    imports: vec![("clock_deadline_in", 60_000); 2],
                },
                Step::Park { imports: vec![] },
                Step::Done {
                    status: 201,
                    body: vec![],
                },
            ]),
        );
        let (start, answer, owner) = job(&executor, &module, 1, None);
        executor.run_dispatch(start);
        let slot = executor
            .slot(owner.instance().expect("instance acquired"))
            .expect("parked");
        let futures = executor
            .rt
            .futures
            .pending_of_dispatch(slot.id, 1, "clock_deadline_in");
        let [first, second] = futures[..] else {
            panic!("two pending operations expected")
        };
        executor.complete_future(
            first,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        assert_eq!(executor.scheduler.depth(), 1);
        let execution = slot.lock_execution();
        let other = app(&executor, "unrelated", FakeBehaviour::done());
        let (unrelated, response, _) = job(&executor, &other, 2, None);
        assert!(executor
            .scheduler
            .push_dispatch(Box::new(unrelated))
            .is_ok());
        executor.start_exec_pool().expect("start the queue worker");
        assert_eq!(
            response
                .recv_timeout(Duration::from_secs(10))
                .expect("unrelated request completes while the instance is busy")
                .status,
            200
        );
        executor.complete_future(
            second,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        assert_eq!(
            executor.scheduler.depth(),
            0,
            "the owner retains one deferred wake"
        );
        drop(execution);
        assert_eq!(
            answer
                .recv_timeout(Duration::from_secs(10))
                .expect("both pending completions are served after handoff")
                .status,
            201
        );
        assert_eq!(owner.usage().slices, 3);
        executor.shutdown();
    }

    #[test]
    fn a_wake_visit_runs_one_slice_and_requeues_remaining_completions() {
        let executor = before_starting_worker("bounded-wake");
        let module = app(
            &executor,
            "bounded-wake",
            FakeBehaviour::program([
                Step::Park {
                    imports: vec![("clock_deadline_in", 60_000), ("clock_deadline_in", 60_000)],
                },
                Step::Park { imports: vec![] },
                Step::Done {
                    status: 200,
                    body: b"done".to_vec(),
                },
            ]),
        );
        let rec = http(1);
        let owner = executor
            .completion_owner(&module, &rec)
            .expect("dispatch owner");
        let (sender, response) = std::sync::mpsc::sync_channel(1);
        executor.run_dispatch(AcceptedInvocation {
            module,
            target: RequestRoute::Handler { route: "/".into() }.into(),
            rec,
            responder: sender.into(),
            stream: None,
            upload: None,
            completion: owner.clone(),
        });
        let slot = executor
            .slot(owner.instance().expect("instance acquired"))
            .expect("resident");
        let futures = executor
            .rt
            .futures
            .pending_of_dispatch(slot.id, 1, "clock_deadline_in");
        assert_eq!(futures.len(), 2);
        let execution = slot.lock_execution();
        for future in futures {
            executor.rt.settle_future(
                future,
                isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
            );
        }
        assert_eq!(
            executor.scheduler.depth(),
            0,
            "notifications wait with the owner"
        );
        drop(execution);
        assert_eq!(executor.scheduler.depth(), 1);
        let Visit::Wake(wake) = executor.scheduler.pop(0).expect("first wake") else {
            panic!("wake expected")
        };
        executor.run_reserved_wake(wake);
        assert_eq!(
            owner.usage().slices,
            2,
            "initial dispatch plus one wake slice"
        );
        assert_eq!(
            response.try_recv().unwrap_err(),
            std::sync::mpsc::TryRecvError::Empty
        );
        assert_eq!(
            executor.scheduler.depth(),
            1,
            "remaining completion is requeued"
        );
        let Visit::Wake(wake) = executor.scheduler.pop(0).expect("second wake") else {
            panic!("wake expected")
        };
        executor.run_reserved_wake(wake);
        assert_eq!(owner.usage().slices, 3);
        assert_eq!(
            response
                .try_recv()
                .expect("completed response")
                .body
                .as_ref(),
            b"done"
        );
        executor.shutdown();
    }

    #[test]
    fn only_request_dispatches_refresh_instance_demand() {
        let executor = executor(crate::fakes::execution_config("demand-recency"));
        let module = app(&executor, "demand-recency", FakeBehaviour::done());
        let mut request = http(1);
        request.now_ms = 10;
        let result = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                request,
                Duration::from_secs(10),
            )
            .expect("request response");
        let slot = executor.slot(result.instance).expect("request instance");
        assert_eq!(slot.last_used_ms(), 10);
        assert!(wait_for(
            || executor.lifecycle.modules.read()[&module].pool.idle() == 1,
            Duration::from_secs(10),
        ));
        let mut timer = http(2);
        timer.kind = DispatchKind::Background;
        timer.now_ms = 100;
        let result = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                timer,
                Duration::from_secs(10),
            )
            .expect("timer result");
        assert_eq!(result.instance, slot.id);
        assert_eq!(slot.last_used_ms(), 10);
        executor.shutdown();
    }

    #[test]
    fn a_grace_kill_opens_only_the_responsible_routes_breaker() {
        let executor = executor(ExecutionConfig {
            breaker: RouteBreakerConfig {
                kill_threshold: 1,
                ..Default::default()
            },
            ..crate::fakes::execution_config("grace-breaker")
        });
        let module = app(
            &executor,
            "grace-breaker",
            FakeBehaviour::program([
                Step::Park { imports: vec![] },
                Step::Park { imports: vec![] },
            ]),
        );
        let waiting = executor
            .submit(
                &module,
                RequestRoute::Handler {
                    route: "/waiting".into(),
                },
                http(1),
            )
            .expect("first request");
        assert!(wait_for(
            || executor
                .resident_ids()
                .first()
                .and_then(|id| executor.slot(*id))
                .is_some_and(|slot| slot.parks() == 1),
            Duration::from_secs(10)
        ));
        let slot = executor
            .slot(executor.resident_ids()[0])
            .expect("parked instance");
        let ignoring = executor
            .submit(
                &module,
                RequestRoute::Handler {
                    route: "/ignoring".into(),
                },
                http(2),
            )
            .expect("second request");
        assert!(wait_for(|| slot.parks() == 2, Duration::from_secs(10)));
        {
            let _execution = slot.lock_execution();
            assert!(executor
                .instances
                .start_grace(slot.id, 2, tokio::time::Instant::now()));
            slot.ctx.background.requested.store(true, Ordering::Release);
        }
        executor.queue_wake(slot.clone());
        assert_eq!(
            ignoring
                .recv_timeout(Duration::from_secs(10))
                .expect("grace result")
                .trap
                .as_deref(),
            Some("cancellation_grace_expired")
        );
        assert_eq!(
            waiting
                .recv_timeout(Duration::from_secs(10))
                .expect("collateral result")
                .trap
                .as_deref(),
            Some("instance_discarded")
        );
        let refused = executor
            .submit(
                &module,
                RequestRoute::Handler {
                    route: "/ignoring".into(),
                },
                http(3),
            )
            .expect("breaker response");
        assert_eq!(
            refused
                .recv_timeout(Duration::from_secs(10))
                .expect("refused request")
                .trap
                .as_deref(),
            Some("breaker_open")
        );
        assert!(executor
            .breaker
            .check(
                &BreakerKey {
                    module,
                    route: "/waiting".into()
                },
                crate::execution_engine::now_ms()
            )
            .is_ok());
        executor.shutdown();
    }
}
