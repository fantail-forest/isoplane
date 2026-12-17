use crate::execution_engine::*;

impl SliceScheduler {
    pub(in crate::execution_engine) fn run_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
        let owner = job.completion.clone();
        owner.in_scope(|| self.run_owned_dispatch(job));
    }

    /// Consume a worker turn only for the restore. Permission to enter
    /// the restored store is sought on a fresh turn after selection.
    pub(in crate::execution_engine) fn restore_candidate(
        self: &Arc<Self>,
        mut job: UnstartedInvocation,
        permit: first_activation::RestorePermit,
    ) {
        let owner = job.completion.clone();
        let restored = owner.in_scope(|| {
            tracing::info_span!("acquire", placement = "first_restore").in_scope(|| {
                self.instances
                    .restore_candidate(&owner.placement()?, permit)
            })
        });
        let restored = match restored {
            Ok(store) => store,
            Err(error) => {
                return InvocationCompletion::finish_unstarted(
                    job,
                    UnstartedCause::Placement(error),
                )
            }
        };
        job.provisional = Some(restored);
        self.return_unstarted(Box::new(job));
    }

    fn run_owned_dispatch(self: &Arc<Self>, mut job: UnstartedInvocation) {
        IN_FLIGHT.replace(Some(Arc::downgrade(&job.completion)));
        let entry = job.completion.registration().clone();
        let lease = match job.provisional.take() {
            Some(restored) => self.instances.publish(&entry, restored),
            None => match job
                .completion
                .placement()
                .and_then(|request| self.instances.acquire(&request))
            {
                Ok(lease) => lease,
                Err(cause) => {
                    return InvocationCompletion::finish_unstarted(
                        job,
                        UnstartedCause::Placement(cause),
                    )
                }
            },
        };
        let InstanceLease {
            slot,
            phase:
                state::Reservation {
                    allocation,
                    activated_for_hold,
                },
        } = lease;
        if activated_for_hold {
            job.completion.activated_for_hold();
        }
        if allocation == Allocation::Joined {
            self.start_shared(&slot, &entry, job);
        } else {
            let _execution = slot.lock_execution();
            self.begin_dispatch(&slot, &entry, job, allocation);
        }
    }

    fn start_shared(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        job: UnstartedInvocation,
    ) {
        match slot.try_lock_execution() {
            Some(_execution) => self.begin_dispatch(slot, entry, job, Allocation::Joined),
            None => {
                self.instances
                    .queue_start(slot.id, Allocation::Joined, Instant::now(), job);
                self.queue_wake(slot.clone());
            }
        }
    }

    /// Begins a dispatch on `slot` and runs its first slice; the caller holds
    /// the instance's execution lock. A dispatch that joined an instance
    /// already running others ([`Allocation::Joined`]) holds a reserved
    /// place there until now.
    fn begin_dispatch(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        job: UnstartedInvocation,
        src: Allocation,
    ) {
        match WasmSandbox::claim(&slot.store) {
            Ok(permit) => self.enter_start(slot, entry, job, src, permit),
            Err(EntryError::Busy) => {
                self.instances
                    .queue_start(slot.id, src, Instant::now(), job);
                self.wait_for_store(slot);
            }
            Err(EntryError::NotResident(_)) => {
                if src == Allocation::Joined {
                    self.completion.refuse_joined_start(slot.id, job);
                } else {
                    self.instances.forget(slot);
                    InvocationCompletion::finish_unstarted(job, UnstartedCause::EntryRefused);
                }
                self.completion.refuse_queued_starts(slot.id);
            }
        }
    }

    /// Keep a single wake off the runnable lanes until the reservation
    /// returns. Shutdown owns all queued starts even if this wait is cancelled.
    pub(super) fn wait_for_store(&self, slot: &Arc<ResidentInstance>) {
        let Some(wake) = slot.reserve_wake() else {
            return;
        };
        let ready = Arc::downgrade(&self.ready);
        self.tasks.spawn(async move {
            WasmSandbox::available(&wake.slot.store).await;
            if let Some(queue) = ready.upgrade() {
                queue.push_reserved(wake);
            }
        });
    }

    fn enter_start(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
        job: UnstartedInvocation,
        src: Allocation,
        guard: SlicePermit<'_>,
    ) {
        let did = job.rec.dispatch_id;
        let joined = src == Allocation::Joined;
        let decision = job
            .completion
            .placement()
            .and_then(|request| self.instances.authorize_start(slot, src, &request));
        let Ok(instances::StartDecision::Enter(request)) = decision else {
            drop(guard);
            let shared = self.instances.placement(entry);
            if !joined || self.instances.release_reservation(slot.id) == 0 {
                if slot.is_retiring() {
                    drop(shared);
                    self.completion.evict_instance(slot);
                } else {
                    self.instances.release_to_pool(entry, slot);
                    drop(shared);
                    if slot.state() != LifecycleTier::Discarded {
                        self.instances.watch_idle_timers(slot, entry);
                    }
                }
            }
            if let Err(cause) = decision {
                InvocationCompletion::finish_unstarted(job, UnstartedCause::Placement(cause));
            } else {
                self.return_unstarted(Box::new(job));
            }
            return;
        };
        if joined {
            self.instances
                .note_acquired(Allocation::Joined, Duration::ZERO);
        }
        let acquired = src.label();
        job.completion.acquired(slot.id, acquired);
        let budget = job.completion.next_budget();
        // The cancellation future is allocated before the guest is entered,
        // because the epoch callback that completes it runs with the guest on
        // the stack.
        let mut job = job;
        job.rec.cancel_future = self
            .operations
            .alloc_cancellation(slot.id, job.rec.dispatch_id);

        self.instances.insert_active(
            slot.id,
            InFlight {
                _request: Some(request),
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
        self.ready
            .metrics
            .dispatches
            .fetch_add(1, Ordering::Relaxed);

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
            let scheduler = Arc::downgrade(self);
            let owner = Arc::downgrade(slot);
            let cancelled = Arc::downgrade(&dispatch);
            let response = Arc::downgrade(stream);
            let did = job.rec.dispatch_id;
            stream.on_end_requested(Box::new(move || {
                if let (Some(scheduler), Some(slot), Some(response)) =
                    (scheduler.upgrade(), owner.upgrade(), response.upgrade())
                {
                    if response.is_cancelled() || response.failure().is_some() {
                        if let Some(dispatch) = cancelled.upgrade() {
                            dispatch.request_cancellation();
                        }
                        scheduler.completion.arm_grace(&slot, did);
                    }
                    scheduler.queue_wake(slot);
                }
            }));
        }
        drop(dispatch);

        if self
            .completion
            .end_stream_at_boundary(slot, entry, did, None)
            .is_some()
        {
            return;
        }

        let outcome = {
            job.completion.begin_slice();
            tracing::info_span!("guest_slice")
                .in_scope(|| self.enter(guard, SliceEntry::Start(&job.rec), budget))
        };

        // A completion that landed while the dispatch was Hot waited on the
        // reentrancy rule; hand the instance to the wake lane for it.
        if self
            .completion
            .settle(InstanceLease::turn(slot, &job.completion), Ok(outcome))
            != BoundaryAction::Discard
        {
            self.schedule_remaining(slot);
        }
    }

    pub(in crate::execution_engine) fn queue_wake(&self, slot: Arc<ResidentInstance>) {
        self.ready.push_wake(WakeItem { slot });
    }

    /// Runs one guest slice, then returns remaining work to the queue.
    pub(in crate::execution_engine) fn run_reserved_wake(
        self: &Arc<Self>,
        wake: crate::execution_engine::instances::resident::WakeReservation,
    ) {
        let slot = wake.slot.clone();
        let queue = self.ready.clone();
        let Some(_execution) = slot.claim_wake(move || queue.push_reserved(wake)) else {
            return;
        };
        self.visit_wake(&slot);
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn run_queued_wake(self: &Arc<Self>, slot: &ResidentInstance) {
        assert_eq!(self.ready.depth(), 1, "expected one queued notification");
        let Visit::Wake(wake) = self.ready.pop(0).expect("queued notification") else {
            panic!("expected wake");
        };
        assert_eq!(wake.slot.id, slot.id);
        self.run_reserved_wake(wake);
        self.ready.job_done(0);
    }

    fn visit_wake(self: &Arc<Self>, slot: &Arc<ResidentInstance>) {
        if self
            .instances
            .active_registration(slot.id)
            .is_some_and(|entry| self.completion.kill_after_grace(slot, &entry))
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
        if !self.instances.has_starts(slot.id) {
            return false;
        }
        let permit = match WasmSandbox::claim(&slot.store) {
            Ok(permit) => permit,
            Err(EntryError::Busy) => {
                self.wait_for_store(slot);
                return true;
            }
            Err(EntryError::NotResident(_)) => {
                self.completion.refuse_queued_starts(slot.id);
                if !self.instances.occupied(slot.id) {
                    self.instances.forget(slot);
                }
                return true;
            }
        };
        let Some(state::WaitingStart {
            queued,
            source,
            job,
        }) = self.instances.next_start(slot.id)
        else {
            return false;
        };
        let owner = job.completion.clone();
        self.waited_for_thread(&owner, queued.elapsed());
        IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
        let entry = owner.registration().clone();
        owner.in_scope(|| self.enter_start(slot, &entry, job, source, permit));
        true
    }

    pub(in crate::execution_engine) fn has_starts(&self, instance: InstanceId) -> bool {
        self.instances.has_starts(instance)
    }

    /// Runs the instance's ready slices; true when none remain.
    fn run_woken(self: &Arc<Self>, slot: &Arc<ResidentInstance>) -> bool {
        let slot = slot.clone();
        let Some(entry) = self.instances.active_registration(slot.id) else {
            return true;
        };
        if self.completion.kill_after_grace(&slot, &entry) {
            return true;
        }
        for dispatch in self.instances.active_dispatch_ids(slot.id) {
            if self
                .completion
                .end_stream_at_boundary(&slot, &entry, dispatch, None)
                .is_some()
                && !self.instances.occupied(slot.id)
            {
                return true;
            }
        }

        loop {
            // The instance is entered before the result is taken out, so a
            // result is never pulled with nowhere to deliver it. A busy
            // instance drains the result itself when its call returns.
            let guard = match WasmSandbox::claim(&slot.store) {
                Ok(g) => g,
                Err(EntryError::Busy) => {
                    self.wait_for_store(&slot);
                    return true;
                }
                Err(EntryError::NotResident(_)) => {
                    self.completion.fail_instance(
                        &slot,
                        TerminalReason::EntryRefused,
                        503,
                        "instance_unavailable",
                    );
                    return true;
                }
            };
            let Some(ticket) = self
                .operations
                .next(slot.id, operations::Selection::Foreground)
            else {
                return true;
            };
            let Some(owner) = self.instances.owner(slot.id, ticket.dispatch()) else {
                self.operations.abandon(ticket);
                continue;
            };
            let ready = match self.operations.take(&guard, &ticket) {
                operations::OperationRead::Ready(ready) => ready,
                operations::OperationRead::Pending => return true,
                operations::OperationRead::Stale => continue,
            };
            IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
            return owner.in_scope(|| self.run_woken_slice(&slot, guard, ready, &owner));
        }
    }

    /// Delivers one ready result in a slice of its dispatch. Returns true when
    /// the instance takes no more wakes in this loop.
    fn run_woken_slice(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        guard: SlicePermit<'_>,
        ready: crate::execution_engine::operations::Ready,
        owner: &Arc<InvocationOwner>,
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
            self.enter(
                guard,
                SliceEntry::Resume {
                    dispatch: ready.dispatch,
                    operation: ready.future,
                    result: &ready.result,
                },
                budget,
            )
        });
        self.completion
            .settle(InstanceLease::turn(slot, owner), Ok(outcome))
            == BoundaryAction::Discard
            || !self.has_runnable(slot)
    }

    /// Records how long a slice of `owner` waited for its instance's thread
    /// after it was ready to run.
    pub(in crate::execution_engine) fn waited_for_thread(
        &self,
        owner: &InvocationOwner,
        waited: Duration,
    ) {
        owner.add_thread_wait(waited);
    }

    /// Whether a request has a result it can run now.
    pub(in crate::execution_engine) fn has_runnable(&self, slot: &ResidentInstance) -> bool {
        self.operations.has_runnable(slot.id)
    }
}

#[cfg(test)]
mod tests;
