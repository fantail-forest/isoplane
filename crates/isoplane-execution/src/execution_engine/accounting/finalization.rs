//! Freeze one terminal measurement for the observer, the dispatch log,
//! the caller and, where eligible, the same instance's background work.
use std::time::Duration;

use isoplane_contracts::{
    observation::{ExecutionMeasurement, ExecutionPhase},
    outcome::{Outcome, TerminalReason},
};
use isoplane_sandbox::wasm_sandbox::{ActivationDiagnostic, RemainingBudget};

use super::{ExecutionAccounting, FinalRecord, Usage};
use isoplane_contracts::identity::InstanceId;

/// A credit cannot be duplicated or redeemed at another instance.
pub(in crate::execution_engine) struct AllowanceDonation {
    instance: InstanceId,
    unused: Duration,
}

impl AllowanceDonation {
    fn measured(instance: InstanceId, unused: Duration) -> Self {
        Self { instance, unused }
    }

    pub(in crate::execution_engine) fn redeem(self, instance: InstanceId) -> Option<Duration> {
        (self.instance == instance).then_some(self.unused)
    }
}

pub(in crate::execution_engine) struct Accounted {
    outcome: Option<Outcome>,
    donation: Option<AllowanceDonation>,
}

impl Accounted {
    pub(in crate::execution_engine) fn take_donation(&mut self) -> Option<AllowanceDonation> {
        self.donation.take()
    }
    pub(in crate::execution_engine) fn into_outcome(self) -> Option<Outcome> {
        self.outcome
    }
}

impl Usage {
    pub(super) fn unused(self, budget: RemainingBudget) -> Option<Duration> {
        let spent = self.occupied_ns()?;
        let unused = budget
            .budget_ns()
            .saturating_sub(budget.spent_ns)
            .saturating_sub(spent);
        (unused > 0).then(|| Duration::from_nanos(unused))
    }
}

impl ExecutionAccounting {
    /// Consume the sole final record outside the store and completion
    /// locks. Background turns have a measurement but no caller or credit.
    pub(in crate::execution_engine) fn finish(&self, record: FinalRecord) -> Accounted {
        let elapsed_ns = self.elapsed_ns();
        let measurement = ExecutionMeasurement {
            work: self.work,
            instance: record.evidence.instance,
            reason: record.reason,
            budget: record.usage.grace_end,
            occupied_ns: record.usage.occupied_ns(),
            elapsed_ns,
            slices: record.usage.slices,
        };
        #[cfg(any(test, feature = "test-util"))]
        if measurement.instance.is_some() {
            let metrics = &self.source.metrics;
            *metrics
                .dispatch_outcomes
                .lock()
                .entry((record.reason.label(), record.status))
                .or_default() += 1;
            if let Some(elapsed) = measurement.elapsed_ns {
                metrics.dispatch_us.record(elapsed / 1_000);
            }
        }
        self.source.reports.publish(
            self.source.registration,
            self.source.revision.clone(),
            ExecutionPhase::Terminal(measurement),
        );
        self.log(&record, elapsed_ns);
        let outcome = self.invocation().map(|invocation| Outcome {
            invocation,
            instance: measurement.instance,
            reason: measurement.reason,
            occupied_ns: measurement.occupied_ns,
            budget: measurement.budget,
            slices: measurement.slices,
        });
        let donation = outcome.as_ref().and_then(|result| {
            Some(AllowanceDonation::measured(
                result.instance?,
                record.usage.unused(self.budget)?,
            ))
        });
        Accounted { outcome, donation }
    }

    fn log(&self, record: &FinalRecord, total_wall_ns: Option<u64>) {
        let state = &record.evidence;
        let usage = record.usage;
        let reason = record.reason;
        let status = record.status;
        let instance = state.instance.map(|id| id.0);
        let acquired = state.acquired;
        let activated_for_hold = state.activated_for_hold;
        let acquisition_operation = state.acquisition_operation;
        let (io_kind, os_error) = match state.activation {
            Some(ActivationDiagnostic::Io { kind, os_error }) => {
                (Some(format!("{kind:?}")), os_error)
            }
            _ => (None, None),
        };
        let guest_trap_code = state.guest_trap_code.map(|code| format!("{code:?}"));
        let classify_trap = || match usage.trap_kind {
            Some(kind) => (
                Some(kind.tenant_code()),
                kind != isoplane_sandbox::wasm_sandbox::GuestTrap::Wasm,
            ),
            None if state.guest_trap_code.is_some() => (Some("host_import_trap"), true),
            None => (Some("unclassified_guest_trap"), false),
        };
        let (error_kind, error_classification_complete) = match reason {
            TerminalReason::Success => (None, true),
            TerminalReason::GuestTrap => classify_trap(),
            TerminalReason::AcquisitionFailed => match state.activation {
                Some(ActivationDiagnostic::Io { .. }) => (Some("host_io"), true),
                Some(ActivationDiagnostic::ImageChanged) => {
                    (Some("reloaded_template_differs"), true)
                }
                None => (Some("unclassified_host_error"), false),
            },
            TerminalReason::OccupancyLimit
            | TerminalReason::Expired
            | TerminalReason::Indeterminate
            | TerminalReason::InstanceCapacityUnavailable
            | TerminalReason::MemoryCapacityUnavailable
            | TerminalReason::WallLimit
            | TerminalReason::RequestCancelled
            | TerminalReason::RequestFailed
            | TerminalReason::BudgetExit
            | TerminalReason::BackgroundFailed
            | TerminalReason::BackgroundCancelled
            | TerminalReason::TransportFailure
            | TerminalReason::Shed
            | TerminalReason::EntryRefused
            | TerminalReason::HostPanic
            | TerminalReason::OccupancyClockUnavailable
            | TerminalReason::Stopped
            | TerminalReason::InstanceDiscarded
            | TerminalReason::CancellationGraceExpired => (Some(reason.label()), true),
        };
        self.in_scope(|| tracing::info!(target: isoplane_contracts::observation::COMPLETION_TARGET,
            event = "dispatch_completed", tenant = %self.source.tenant,
            app = %self.source.revision.app, version = %self.source.revision.version,
            dispatch_token = self.token.0, dispatch_id = self.dispatch_id, dispatch_kind = self.kind,
            invocation = self.invocation().map(|id| id.to_string()), registration = ?self.source.registration,
            instance, acquired, activated_for_hold, outcome = reason.label(), status,
            error_kind, error_classification_complete, acquisition_operation, io_kind, os_error, guest_trap_code,
            occupancy_scope = "dispatch_slices_and_reactor_polls", activation_occupancy_included = false,
            slice_occupancy_ns = usage.worker_occupancy_ns,
            reactor_occupancy_ns = usage.reactor_occupancy_ns,
            occupancy_ns = usage.occupancy_ns, occupancy_complete = !usage.incomplete && !usage.in_slice,
            slice_wall_ns = usage.slice_wall_ns,
            slice_wall_max_ns = usage.slice_wall_max_ns,
            thread_wait_ns = usage.thread_wait_ns,
            slice_wall_complete = !usage.in_slice,
            total_wall_ns, total_wall_complete = total_wall_ns.is_some(),
            slices = usage.slices, occupancy_budget_ns = self.budget.budget_ns(),
            slice_wall_cap_ns = u64::from(self.budget.slice_wall_ms_cap) * 1_000_000,
            overage_ns = usage.overage_ns, grace_end = usage.grace_end.map(|phase| phase.as_str()),
            "dispatch completed"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credit_is_instance_specific_and_can_only_be_taken_once() {
        let id = InstanceId::issue().unwrap();
        let other = InstanceId::issue().unwrap();
        let mut accounted = Accounted {
            outcome: None,
            donation: Some(AllowanceDonation::measured(id, Duration::from_nanos(1))),
        };
        assert!(accounted.take_donation().unwrap().redeem(other).is_none());
        assert!(accounted.take_donation().is_none());
        let budget = RemainingBudget::default();
        let all = Usage {
            occupancy_ns: budget.budget_ns(),
            ..Default::default()
        };
        assert_eq!(all.unused(budget), None);
    }
}
