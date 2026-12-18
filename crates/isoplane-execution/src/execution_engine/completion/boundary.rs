use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use isoplane_contracts::guest::status::PollStatus;
use isoplane_sandbox::wasm_sandbox::{Completion, EntryError, ExecutionControl, SliceReport};

use super::{BoundaryAction, InvocationCompletion, InvocationOwner, TerminalReason};
use crate::execution_engine::instances::{
    resident::{Exclusive, LifecycleTier, ResidentInstance},
    InstanceLease, Reuse,
};

/// At an empty stack a dispatch either keeps its rights or returns them.
/// A live stream and a pending poll have different wake sources.
#[derive(Debug, PartialEq, Eq)]
enum DispatchEnd {
    Parked,
    RetainedForStreaming,
    Release(Reuse),
}

fn decide(completion: Completion, streaming_open: bool) -> DispatchEnd {
    match completion {
        Completion::Parked => DispatchEnd::Parked,
        Completion::Done if streaming_open => DispatchEnd::RetainedForStreaming,
        result if result.instance_survives() => DispatchEnd::Release(Reuse::Eligible),
        _ => DispatchEnd::Release(Reuse::Retire),
    }
}

impl InvocationCompletion {
    /// Settle under the same exclusive lease that granted entry. A failed
    /// claim leaves its payload with the queue or operation directory.
    pub(in crate::execution_engine) fn settle(
        self: &Arc<Self>,
        lease: &InstanceLease<Exclusive<'_>>,
        result: Result<(&InvocationOwner, SliceReport), EntryError>,
    ) -> BoundaryAction {
        let slot = lease.resident();
        let (owner, report) = match result {
            Err(error) => return self.end_refused_turn(slot, error),
            Ok(slice) => slice,
        };
        // Only instance work lacks a caller. An explicit timer still
        // receives a reply and terminal receipt.
        let has_caller = owner.accounting.invocation().is_some();
        owner.add_slice(&report);
        if !has_caller {
            slot.background()
                .charge(Duration::from_nanos(report.occupancy_ns));
            return self.settle_background(owner, slot, report);
        }
        if slot.state() != LifecycleTier::Discarded {
            self.instances
                .observe_memory(slot, &owner.entry, report.memory_high_water_bytes);
        }
        self.settle_request(owner, slot, report)
    }

    fn settle_request(
        self: &Arc<Self>,
        owner: &InvocationOwner,
        slot: &Arc<ResidentInstance>,
        out: SliceReport,
    ) -> BoundaryAction {
        let entry = &owner.entry;
        let did = owner.dispatch_id();
        self.arm_grace(slot, did);
        // A latched trap becomes a trap here, before the guest proceeds as
        // though the import had succeeded. An exit is left alone: its
        // latched code is almost always a poisoned import the guest ignored
        // on its way out, and its slot is consistent.
        let latched = slot.scopes().take_trap();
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
        // A dispatch completes only with a response it created. Several
        // dispatches can share this instance's handle table, so one that names
        // another's response fails, and that response stays with its owner.
        let slice_completion = match out.status {
            PollStatus::Done { response }
                if slice_completion == Completion::Done
                    && slot.scopes().platform().is_foreign(did, response) =>
            {
                tracing::warn!(
                    tenant = %entry.tenant(), instance = %slot.id(), dispatch = did, response,
                    "completion named another dispatch's response"
                );
                Completion::Failed
            }
            _ => slice_completion,
        };

        let closed_response = slot
            .scopes()
            .dispatch(did)
            .filter(|dispatch| dispatch.scope.has_reply())
            .and_then(|_| slot.scopes().platform().finished_stream(did));
        let completion = if slice_completion == Completion::Cancelled
            && !slot
                .scopes()
                .dispatch(did)
                .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            Completion::Failed
        } else if slice_completion == Completion::Parked && closed_response.is_some() {
            Completion::Done
        } else {
            slice_completion
        };

        if let Some(action) = self.end_stream_at_boundary(slot, entry, did, Some(slice_completion))
        {
            return action;
        }

        if out.completion == Completion::Parked
            && !matches!(completion, Completion::Trapped | Completion::BudgetKill)
            && slot
                .scopes()
                .dispatch(did)
                .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return self.park_after_slice(slot, entry);
        }

        let streaming = match completion {
            Completion::Parked => false,
            Completion::Cancelled | Completion::Failed => {
                let (status, reason) = if completion == Completion::Cancelled {
                    (499, "request_cancelled")
                } else {
                    (500, "request_failed")
                };
                let result = owner.result(status, vec![], vec![], completion, Some(reason.into()));
                self.respond(slot, did, result);
                false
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
                    .scopes()
                    .dispatch(did)
                    .is_some_and(|dispatch| dispatch.scope.has_reply());
                use isoplane_sandbox::wasm_sandbox::ReplyOutput;
                let (streaming_open, reply) = match slot
                    .scopes()
                    .platform()
                    .collect_reply(response_handle, streams)
                {
                    ReplyOutput::Empty => (
                        false,
                        Some((
                            isoplane_contracts::streams::ReplyHead {
                                status: 204,
                                headers: Vec::new(),
                            },
                            bytes::Bytes::new(),
                        )),
                    ),
                    ReplyOutput::Buffered(head, body) => (false, Some((head, body))),
                    ReplyOutput::Streaming(initial) => (true, initial),
                };
                if let Some((head, body)) = reply {
                    self.respond(
                        slot,
                        did,
                        owner.result(head.status, head.headers, body, completion, None),
                    );
                }

                streaming_open
            }
            // The dispatch still fails with `budget_exceeded`, but nothing was
            // killed: the instance stays warm, and the breaker records neither
            // a kill nor a success, since an exit is the budget working as
            // designed.
            Completion::BudgetExit => {
                let overage = out.overage_ns;
                tracing::info!(
                    tenant = %entry.tenant(), instance = %slot.id(),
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
                false
            }
            Completion::Trapped | Completion::BudgetKill => {
                let killed = completion == Completion::BudgetKill;
                if !killed {
                    self.metrics.traps.fetch_add(1, Ordering::Relaxed);
                }
                // Refuses entry from here; `finish_and_release` settles the
                // pool's books.
                slot.discard();
                let msg = out
                    .trap
                    .as_ref()
                    .map(|trap| {
                        let code = trap.kind.tenant_code();
                        if killed {
                            format!("{code}: execution stopped without unwinding")
                        } else {
                            code.to_owned()
                        }
                    })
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
                false
            }
        };
        match decide(completion, streaming) {
            DispatchEnd::Parked | DispatchEnd::RetainedForStreaming => {
                self.park_after_slice(slot, entry)
            }
            DispatchEnd::Release(Reuse::Eligible) => {
                if completion == Completion::Done {
                    owner.disposed();
                }
                self.finish_request(slot, entry, did)
            }
            DispatchEnd::Release(Reuse::Retire) => {
                self.finish_and_release(slot, entry, did, Reuse::Retire)
            }
        }
    }
}

impl InvocationCompletion {
    /// Instance work has no response stream. A store failure belongs to
    /// this turn. Remaining request owners are collateral discards.
    fn settle_background(
        self: &Arc<Self>,
        owner: &InvocationOwner,
        slot: &Arc<ResidentInstance>,
        report: SliceReport,
    ) -> BoundaryAction {
        let latched = slot.scopes().take_trap();
        let completion = match (report.completion, latched) {
            (Completion::BudgetKill | Completion::BudgetExit, _) | (_, None) => report.completion,
            (_, Some(code)) => {
                owner.host_trap(code);
                Completion::Trapped
            }
        };
        let (reason, status) = match completion {
            Completion::Failed => (TerminalReason::BackgroundFailed, 500),
            Completion::Cancelled => (TerminalReason::BackgroundCancelled, 499),
            Completion::Done | Completion::Parked => (TerminalReason::Success, 204),
            Completion::BudgetExit => (TerminalReason::BudgetExit, 503),
            Completion::Trapped => {
                self.metrics.traps.fetch_add(1, Ordering::Relaxed);
                if report.trap.is_some_and(|trap| {
                    trap.kind == isoplane_sandbox::wasm_sandbox::GuestTrap::ClockFailure
                }) {
                    (TerminalReason::OccupancyClockUnavailable, 500)
                } else {
                    (TerminalReason::GuestTrap, 500)
                }
            }
            Completion::BudgetKill => (InvocationOwner::limit_reason(report.execution_limit), 503),
        };
        owner.select(reason, status);
        let reuse = if completion.instance_survives() {
            self.instances
                .observe_memory(slot, &owner.entry, report.memory_high_water_bytes);
            Reuse::Eligible
        } else {
            slot.discard();
            Reuse::Retire
        };
        self.finish_and_release(slot, &owner.entry, owner.dispatch_id(), reuse)
    }
}

impl InvocationOwner {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_completion_has_its_disposition() {
        use Completion::*;
        assert_eq!(
            decide(Done, false),
            DispatchEnd::Release(Reuse::Eligible),
            "a completed dispatch stays warm"
        );
        assert_eq!(
            decide(Done, true),
            DispatchEnd::RetainedForStreaming,
            "an unfinished streaming response retains its dispatch"
        );
        assert_eq!(
            decide(BudgetExit, false),
            DispatchEnd::Release(Reuse::Eligible),
            "an instance whose dispatch exited after cancellation stays warm"
        );
        assert_eq!(
            decide(BudgetKill, false),
            DispatchEnd::Release(Reuse::Retire),
            "a killed instance is never reused"
        );
        assert_eq!(
            decide(Trapped, false),
            DispatchEnd::Release(Reuse::Retire),
            "a trapped instance is never reused"
        );
        assert_eq!(
            decide(Parked, false),
            DispatchEnd::Parked,
            "a parked dispatch is still in flight"
        );
    }
}
