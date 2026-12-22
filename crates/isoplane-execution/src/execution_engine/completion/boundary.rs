use crate::execution_engine::accounting::statistics::Count;
use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::{Completion, EntryError, SliceReport};

use super::{BoundaryAction, InvocationCompletion, InvocationOwner, TerminalReason};
use crate::execution_engine::{instances::Reuse, state::SettlementLease};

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
        &self,
        slot: &SettlementLease<'_>,
        result: Result<(&Arc<InvocationOwner>, SliceReport), EntryError>,
    ) -> BoundaryAction {
        let (owner, report) = match result {
            Err(error) => return self.end_refused_turn(slot, error),
            Ok(slice) => slice,
        };
        owner.add_slice(&report);
        slot.observe_memory();
        if !owner.is_request() {
            let background = slot.background();
            background.charge_slice(report.occupancy_ns);
            let disposition = self.settle_background(owner, slot, report);
            background.report(owner.entry.tenant(), owner.entry.revision());
            return disposition;
        }
        self.settle_request(owner, slot, report)
    }

    fn settle_request(
        &self,
        owner: &Arc<InvocationOwner>,
        slot: &SettlementLease<'_>,
        out: SliceReport,
    ) -> BoundaryAction {
        let entry = &owner.entry;
        let did = owner.dispatch_id();
        let dispatch = slot.scopes().dispatch(did);
        let cancelling = || {
            dispatch
                .as_ref()
                .is_some_and(|scope| scope.cancellation_requested())
        };
        if cancelling() {
            self.cancellation.arm(&slot.grace_target(owner));
        }
        // An import fault overrides an ordinary return. An exit in grace
        // already has a budget outcome and leaves a reusable instance.
        let (slice_completion, import_fault) = match (out.completion, slot.scopes().take_trap()) {
            (
                Completion::Done | Completion::Cancelled | Completion::Failed | Completion::Parked,
                Some(code),
            ) => {
                owner.host_trap(code);
                (Completion::Trapped, Some(code))
            }
            (completion, _) => (completion, None),
        };
        // A dispatch completes only with a response it created. Several
        // dispatches can share this instance's handle table, so one that names
        // another's response fails, and that response stays with its owner.
        let response_handle = out.response();
        let slice_completion = match response_handle {
            Some(response)
                if slice_completion == Completion::Done
                    && slot.scopes().streams().is_foreign(did, response) =>
            {
                tracing::warn!(
                    tenant = %entry.tenant(), instance = %slot.id(), dispatch = did.number(), response = response.number(),
                    "completion named another dispatch's response"
                );
                Completion::Failed
            }
            _ => slice_completion,
        };

        let attached = dispatch.as_ref().is_some_and(|scope| scope.has_reply());
        let closed_response = if attached {
            slot.scopes().streams().finished_stream(did)
        } else {
            None
        };
        let completion = match slice_completion {
            Completion::Cancelled if !cancelling() => Completion::Failed,
            Completion::Parked if closed_response.is_some() => Completion::Done,
            completion => completion,
        };
        // A pending disconnect can close the dispatch below. Do not retain
        // the scope through teardown or cache cancellation across that call.
        drop(dispatch);
        if let Some(action) = self.end_stream_at_boundary(slot, did, Some(slice_completion)) {
            return action;
        }

        if out.completion == Completion::Parked
            && !matches!(completion, Completion::Trapped | Completion::BudgetKill)
            && slot
                .scopes()
                .dispatch(did)
                .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return self.park_after_slice(slot);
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
                owner.respond(slot, result);
                false
            }
            Completion::Done => {
                let output = slot
                    .scopes()
                    .streams()
                    .collect_reply(response_handle.or(closed_response), attached);
                owner.deliver_output(slot, output)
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
                owner.respond(slot, result);
                false
            }
            Completion::Trapped | Completion::BudgetKill => {
                let killed = completion == Completion::BudgetKill;
                if !killed {
                    self.metrics.count(Count::Trap);
                }
                // Refuses entry from here; `finish_and_release` settles the
                // pool's books.
                slot.discard_store();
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
                    .or_else(|| import_fault.map(|code| format!("capability_violation: {code:?}")))
                    .unwrap_or_else(|| "trap".into());
                let status = if killed { 503 } else { 500 };
                let result = owner.result(
                    status,
                    vec![],
                    msg.clone().into_bytes(),
                    completion,
                    Some(msg),
                );
                owner.respond(slot, result);
                false
            }
        };
        match decide(completion, streaming) {
            DispatchEnd::Parked | DispatchEnd::RetainedForStreaming => self.park_after_slice(slot),
            DispatchEnd::Release(Reuse::Eligible) => self.finish_request(slot, owner),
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
        &self,
        owner: &InvocationOwner,
        slot: &SettlementLease<'_>,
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
                self.metrics.count(Count::Trap);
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
            Reuse::Eligible
        } else {
            slot.discard_store();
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
