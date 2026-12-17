use crate::execution_engine::*;

impl ExecutionEngine {
    pub(in crate::execution_engine) fn run_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
        let owner = job.completion.clone();
        owner.in_scope(|| self.run_owned_dispatch(job));
    }

    fn run_owned_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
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
        let acquired = tracing::info_span!("acquire")
            .in_scope(|| self.instances.acquire_handler(self, &entry, idle));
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
        job: UnstartedInvocation,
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
        job: UnstartedInvocation,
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
        let ineligible = refusal.is_none() && !self.instances.admit_start(slot, src);
        if refusal.is_some() || ineligible {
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
                self.scheduler.return_unstarted(Box::new(job));
            }
            return;
        }
        if joined {
            self.note_acquired(AcquireSource::Shared, Duration::ZERO);
        }
        let acquired = src.label();
        job.completion.acquired(slot.id, acquired);
        let budget = job.completion.next_budget();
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
        if entry.debug_occupancy_ms.is_none() {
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
            job.completion.add_slice(&self.metrics, &out);
            if slot.state() != LifecycleTier::Discarded {
                self.instances.observe_memory(slot, entry);
            }
            out
        };

        // A completion that landed while the dispatch was Hot waited on the
        // reentrancy rule; hand the instance to the wake lane for it.
        if !job.completion.settle(self, slot, outcome) {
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
        owner.add_slice(&self.metrics, &outcome);
        if slot.state() != LifecycleTier::Discarded {
            self.instances.observe_memory(slot, entry);
        }

        owner.settle(self, slot, outcome)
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

    /// Whether a request has a result it can run now.
    pub(in crate::execution_engine) fn has_runnable(&self, slot: &ResidentInstance) -> bool {
        self.rt.futures.has_runnable(slot.id)
    }
}

#[cfg(test)]
mod tests;
