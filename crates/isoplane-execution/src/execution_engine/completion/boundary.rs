use crate::execution_engine::*;

impl InvocationCompletion {
    /// Interpret one returned slice while the instance is still exclusively held.
    /// True ends this visit. A streaming reply can outlive the guest call.
    pub(in crate::execution_engine) fn settle(
        &self,
        engine: &Arc<ExecutionEngine>,
        slot: &Arc<ResidentInstance>,
        out: SliceReport,
    ) -> bool {
        let entry = &self.entry;
        let did = self.dispatch_id();
        engine.arm_grace(slot, did);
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
                self.host_trap(code);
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

        if engine.end_stream_at_boundary(slot, entry, did, Some(slice_completion)) {
            return true;
        }

        if out.completion == Completion::Parked
            && !matches!(completion, Completion::Trapped | Completion::BudgetKill)
            && slot
                .ctx
                .dispatch(did)
                .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return engine.park_after_slice(slot, entry);
        }

        match completion {
            Completion::Parked => engine.park_after_slice(slot, entry),
            Completion::Cancelled | Completion::Failed => {
                let (status, reason) = if completion == Completion::Cancelled {
                    (499, "request_cancelled")
                } else {
                    (500, "request_failed")
                };
                let result = self.result(status, vec![], vec![], completion, Some(reason.into()));
                engine.respond(slot, did, result);
                engine.finish_with_instance_work_handover(slot, entry, did, warm())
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
                    engine.respond(
                        slot,
                        did,
                        self.result(status, headers, body, completion, None),
                    );
                }

                match decide(completion, streaming_open) {
                    DispatchEnd::RetainedForStreaming => engine.park_after_slice(slot, entry),
                    DispatchEnd::Disposed(d) => {
                        self.disposed();
                        engine.finish_with_instance_work_handover(slot, entry, did, d)
                    }
                    DispatchEnd::Parked => engine.park_after_slice(slot, entry),
                }
            }
            // The dispatch still fails with `budget_exceeded`, but nothing was
            // killed: the instance stays warm, and the breaker records neither
            // a kill nor a success, since an exit is the budget working as
            // designed.
            Completion::BudgetExit => {
                let overage = out.overage_ns;
                tracing::info!(
                    tenant = %entry.lease.owner, instance = %slot.id,
                    overage_us = overage / 1_000,
                    "budget exit: dispatch returned inside its grace window"
                );
                let msg = format!(
                    "budget_exceeded: occupancy budget elapsed; the dispatch returned inside its \
                     grace window and used {:.3} ms of overage",
                    overage as f64 / 1e6
                );
                let result =
                    self.result(503, vec![], msg.clone().into_bytes(), completion, Some(msg));
                engine.respond(slot, did, result);
                match decide(completion, false) {
                    DispatchEnd::Disposed(d) => {
                        engine.finish_with_instance_work_handover(slot, entry, did, d)
                    }
                    DispatchEnd::Parked | DispatchEnd::RetainedForStreaming => {
                        engine.park_after_slice(slot, entry)
                    }
                }
            }
            Completion::Trapped | Completion::BudgetKill => {
                let killed = completion == Completion::BudgetKill;
                if !killed {
                    engine.metrics.traps.fetch_add(1, Ordering::Relaxed);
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
                let result = self.result(
                    status,
                    vec![],
                    msg.clone().into_bytes(),
                    completion,
                    Some(msg),
                );
                engine.respond(slot, did, result);
                engine.finish_and_release(slot, entry, did, evict())
            }
        }
    }
}

impl InvocationCompletion {
    /// Instance work has no response stream. A store failure belongs to
    /// this turn. Remaining request owners are collateral discards.
    pub(in crate::execution_engine) fn settle_background(
        &self,
        engine: &Arc<ExecutionEngine>,
        slot: &Arc<ResidentInstance>,
        report: SliceReport,
    ) {
        let latched = slot.ctx.take_trap();
        let completion = match (report.completion, latched) {
            (Completion::BudgetKill | Completion::BudgetExit, _) | (_, None) => report.completion,
            (_, Some(code)) => {
                self.host_trap(code);
                Completion::Trapped
            }
        };
        let (reason, status) = match completion {
            Completion::Failed => (TerminalReason::BackgroundFailed, 500),
            Completion::Cancelled => (TerminalReason::BackgroundCancelled, 499),
            Completion::Done | Completion::Parked => (TerminalReason::Success, 204),
            Completion::BudgetExit => (TerminalReason::BudgetExit, 503),
            Completion::Trapped => {
                engine.metrics.traps.fetch_add(1, Ordering::Relaxed);
                if report.trap.is_some_and(|trap| {
                    trap.kind == isoplane_sandbox::wasm_sandbox::TrapKind::OccupancyClockUnavailable
                }) {
                    (TerminalReason::OccupancyClockUnavailable, 500)
                } else {
                    (TerminalReason::GuestTrap, 500)
                }
            }
            Completion::BudgetKill => (Self::limit_reason(report.execution_limit), 503),
        };
        self.select(reason, status);
        let disposition = if completion.instance_survives() {
            engine.instances.observe_memory(slot, &self.entry);
            warm()
        } else {
            slot.discard();
            evict()
        };
        engine.finish_and_release(slot, &self.entry, self.dispatch_id(), disposition);
    }

    pub(super) fn limit_reason(
        limit: Option<isoplane_sandbox::wasm_sandbox::ExecutionLimit>,
    ) -> TerminalReason {
        use isoplane_sandbox::wasm_sandbox::ExecutionLimit;
        match limit {
            Some(ExecutionLimit::Wall) => TerminalReason::WallLimit,
            Some(ExecutionLimit::Occupancy) | None => TerminalReason::OccupancyLimit,
        }
    }
}
