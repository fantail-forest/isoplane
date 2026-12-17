//! A single execution record survives every suspension and owner handoff.
//! Completion serializes updates with the terminal decision. No response or
//! route state participates in measuring the invocation.
mod aggregate;
mod reporting;
pub(super) use reporting::ExecutionReports;
pub(super) mod clock;
mod grace;
pub(super) mod reactor;
pub(super) mod statistics;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use isoplane_sandbox::wasm_sandbox::{
    BudgetEnd, ExecutionLimit, Metering, SliceBudget, SliceReport, TrapKind,
};

pub use aggregate::ApplicationUsage;
pub use clock::{try_read_mono_ns, OccupancyInterval};

fn add_occupied(total: &AtomicU64, ns: u64) {
    let _ = total.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        Some(old.saturating_add(ns))
    });
}

pub(super) type CompletionClock = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    pub(super) occupancy_ns: u64,
    pub(super) worker_occupancy_ns: u64,
    pub(super) reactor_occupancy_ns: u64,
    pub(super) slice_wall_ns: u64,
    /// The longest of the dispatch's slices.
    pub(super) slice_wall_max_ns: u64,
    /// Time the dispatch's slices spent ready to run, waiting for the
    /// instance's thread while other dispatches' slices ran.
    pub(super) thread_wait_ns: u64,
    pub(super) slices: u32,
    pub(super) incomplete: bool,
    pub(super) in_slice: bool,
    pub(super) overage_ns: u64,
    pub(super) limit: Option<ExecutionLimit>,
    pub(super) grace_end: Option<BudgetEnd>,
    pub(super) trap_kind: Option<TrapKind>,
}

impl Usage {
    pub(super) fn occupied_ns(self) -> Option<u64> {
        (!self.incomplete && !self.in_slice).then_some(self.occupancy_ns)
    }
}

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Open,
    /// No further entry. Polls that already joined still owe their intervals.
    Draining,
    Closed,
}

#[derive(Default)]
pub(super) struct ExecutionRecord {
    pub(super) usage: Usage,
    phase: Phase,
    polls: usize,
}

fn charge(total: &mut u64, ns: u64) -> bool {
    let overflow = total.checked_add(ns).is_none();
    *total = total.saturating_add(ns);
    overflow
}

impl ExecutionRecord {
    pub(super) fn closing(&self) -> bool {
        self.phase != Phase::Open
    }

    pub(super) fn add_thread_wait(&mut self, waited: Duration) {
        let ns = u64::try_from(waited.as_nanos()).unwrap_or_else(|_| {
            self.usage.incomplete = true;
            u64::MAX
        });
        self.usage.incomplete |= charge(&mut self.usage.thread_wait_ns, ns);
    }

    pub(super) fn begin_slice(&mut self) {
        self.usage.in_slice = true;
        self.usage.incomplete |= self.usage.slices == u32::MAX;
        self.usage.slices = self.usage.slices.saturating_add(1);
    }

    pub(super) fn begin_poll(&mut self) -> bool {
        if self.closing() {
            return false;
        }
        self.polls += 1;
        true
    }

    pub(super) fn charge_poll(&mut self, ns: Option<u64>) {
        let Some(ns) = ns else {
            self.usage.incomplete = true;
            return;
        };
        self.usage.incomplete |= charge(&mut self.usage.occupancy_ns, ns);
        self.usage.incomplete |= charge(&mut self.usage.reactor_occupancy_ns, ns);
    }

    /// The final poll inherits the obligation to publish the terminal record.
    pub(super) fn end_poll(&mut self) -> bool {
        self.polls -= 1;
        self.phase == Phase::Draining && self.polls == 0
    }
}

/// Monotonic elapsed time spans waits. Only hot intervals consume the budget.
pub(super) struct ExecutionAccounting {
    pub(super) budget: SliceBudget,
    started_ns: Option<u64>,
    clock: CompletionClock,
}

impl ExecutionAccounting {
    pub(super) fn start(budget: SliceBudget, clock: CompletionClock) -> Self {
        Self {
            budget,
            started_ns: clock(),
            clock,
        }
    }

    pub(super) fn elapsed_ns(&self) -> Option<u64> {
        self.started_ns
            .zip((self.clock)())
            .and_then(|(start, end)| end.checked_sub(start))
    }

    pub(super) fn remaining(&self, usage: Usage) -> SliceBudget {
        self.budget
            .after(self.budget.spent_ns.saturating_add(usage.occupancy_ns))
    }

    pub(super) fn charge(&self, record: &mut ExecutionRecord, slice: &SliceReport) {
        let usage = &mut record.usage;
        usage.in_slice = false;
        if slice.occupancy_measurement == Metering::NotExecuted {
            usage.slices = usage.slices.saturating_sub(1);
        }
        usage.incomplete |= charge(&mut usage.occupancy_ns, slice.occupancy_ns);
        usage.incomplete |= charge(&mut usage.worker_occupancy_ns, slice.occupancy_ns);
        usage.incomplete |= charge(&mut usage.slice_wall_ns, slice.wall_ns);
        usage.slice_wall_max_ns = usage.slice_wall_max_ns.max(slice.wall_ns);
        usage.incomplete |= slice.occupancy_measurement == Metering::Incomplete;
        usage.overage_ns = slice.overage_ns;
        usage.limit = slice.execution_limit;
        usage.grace_end = slice.grace_end;
        usage.trap_kind = slice.trap.as_ref().map(|trap| trap.kind);
    }

    /// Never block the worker or poll thread waiting for another join.
    pub(super) fn finish(&self, record: &mut ExecutionRecord) -> Option<(Usage, Option<Duration>)> {
        if record.phase == Phase::Closed {
            return None;
        }
        if record.polls != 0 {
            record.phase = Phase::Draining;
            return None;
        }
        record.phase = Phase::Closed;
        let usage = record.usage;
        let donation = usage.occupied_ns().map(|spent| {
            Duration::from_nanos(
                self.budget
                    .budget_ns()
                    .saturating_sub(self.budget.spent_ns)
                    .saturating_sub(spent),
            )
        });
        Some((usage, donation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalization_counts_overlapping_polls_once_and_never_reopens() {
        let accounting = ExecutionAccounting::start(SliceBudget::default(), Arc::new(|| Some(0)));
        let mut record = ExecutionRecord::default();
        assert!(record.begin_poll());
        assert!(record.begin_poll());
        assert!(accounting.finish(&mut record).is_none());
        assert!(!record.begin_poll());
        record.charge_poll(Some(15));
        assert!(!record.end_poll());
        record.charge_poll(Some(25));
        assert!(record.end_poll());
        let (usage, donation) = accounting.finish(&mut record).unwrap();
        assert_eq!(usage.occupied_ns(), Some(40));
        assert_eq!(
            donation,
            Some(Duration::from_nanos(accounting.budget.budget_ns() - 40))
        );
        assert!(!record.begin_poll());
        assert!(accounting.finish(&mut record).is_none());
    }

    #[test]
    fn missing_or_overflowing_intervals_cannot_donate_or_certify_usage() {
        let accounting = ExecutionAccounting::start(SliceBudget::default(), Arc::new(|| None));
        for last in [None, Some(u64::MAX)] {
            let mut record = ExecutionRecord::default();
            record.charge_poll(Some(11));
            record.charge_poll(last);
            let (usage, donation) = accounting.finish(&mut record).unwrap();
            assert_eq!(usage.occupied_ns(), None);
            assert_eq!(donation, None);
            assert_eq!(
                usage.occupancy_ns,
                if last.is_some() { u64::MAX } else { 11 }
            );
        }
        let app = ApplicationUsage::new();
        app.record_interval(Some(u64::MAX - 10));
        app.record_interval(Some(20));
        assert_eq!(app.occupancy_ns(), u64::MAX);
    }
}
