//! One call with a frozen clock and the budget supplied by the scheduler.
use isoplane_contracts::identity::DispatchId;
pub(crate) mod clock;
#[cfg(feature = "local-debug")]
mod debug;
pub(crate) mod watchdog;
#[cfg(feature = "local-debug")]
pub(super) use debug::DebugDispatch;

use crate::wasm_sandbox::api::{
    BudgetEnd, CaptureError, Completion, EntryError, ExecutionLimit, GuestFailure, GuestTrap,
    InitializationStep, Metering, RemainingBudget, SliceEntry, SliceReport,
};
use crate::wasm_sandbox::store::{
    context::Meter, InstanceStore, PrivateStore, ResidentGuest, StoreGuard,
};
use clock::interval_occupancy_ns;
use isoplane_contracts::guest::invocation::GuestDispatch;
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_contracts::guest::status::PollStatus;
use std::time::Instant;

pub(crate) enum Entry<'a> {
    Handle(&'a GuestDispatch),
    /// The dispatch the slice runs, the completed future and its result.
    Wake(
        DispatchId,
        crate::wasm_sandbox::OperationId,
        &'a ResultRecord,
    ),
    GcHint(u8),
    Initialize,
    InitializeRuntime,
}

impl Entry<'_> {
    fn export_name(&self) -> &'static str {
        match self {
            Entry::Handle(_) => "isoplane_handle",
            Entry::Wake(..) => "isoplane_wake",
            Entry::GcHint(_) => "isoplane_gc_hint",
            Entry::Initialize => "isoplane_initialize",
            Entry::InitializeRuntime => "isoplane_initialize_runtime",
        }
    }
}

struct HotSlice<'a>(&'a crate::wasm_sandbox::entry::watchdog::Shared);

impl<'a> HotSlice<'a> {
    fn new(watchdog: &'a crate::wasm_sandbox::entry::watchdog::Shared) -> Self {
        watchdog.enter_hot();
        Self(watchdog)
    }
}

impl Drop for HotSlice<'_> {
    fn drop(&mut self) {
        self.0.exit_hot();
    }
}

impl<'a> From<SliceEntry<'a>> for Entry<'a> {
    fn from(call: SliceEntry<'a>) -> Self {
        match call {
            SliceEntry::Start(record) => Self::Handle(record),
            SliceEntry::Resume {
                dispatch,
                operation,
                result,
            } => Self::Wake(dispatch, operation, result),
            SliceEntry::Background { operation, result } => {
                Self::Wake(DispatchId::BACKGROUND, operation, result)
            }
        }
    }
}

/// A successful claim holds the backend and the clock reading together.
/// Abandoning it before entry simply returns the loan. This right cannot
/// migrate to a different worker or outlive its store.
#[must_use]
pub struct SlicePermit<'store> {
    guard: StoreGuard<'store>,
    worker: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl SlicePermit<'_> {
    /// Operation ownership and generation are checked separately by the caller.
    pub fn permits(&self, instance: isoplane_contracts::identity::InstanceId) -> bool {
        self.guard.permits(instance)
    }
}

pub(super) struct SliceExecutor;

impl SliceExecutor {
    pub(super) fn claim(store: &InstanceStore) -> Result<SlicePermit<'_>, EntryError> {
        Ok(SlicePermit {
            guard: store.enter()?,
            worker: std::marker::PhantomData,
        })
    }

    pub(super) fn run(
        mut permit: SlicePermit<'_>,
        call: SliceEntry<'_>,
        budget: RemainingBudget,
    ) -> SliceReport {
        if permit.guard.revoked() {
            return Self::refuse(
                GuestTrap::Discarded,
                "store revoked before guest entry".into(),
            );
        }
        let (resident, started_ns) = permit.guard.resident();
        let report = match resident {
            ResidentGuest::Prepared(state) => Self::execute(state, call.into(), budget, started_ns),
            #[cfg(feature = "local-debug")]
            ResidentGuest::Debug(debug) => debug.enter(call, budget, started_ns),
            #[cfg(any(test, feature = "test-util"))]
            ResidentGuest::Fixture(guest) => guest.enter(call, budget, started_ns),
        };
        if !report.completion.instance_survives() || permit.guard.has_trap() {
            permit.guard.poison();
        }
        report
    }

    pub(super) fn refuse(kind: GuestTrap, why: String) -> SliceReport {
        SliceReport {
            status: PollStatus::Trapped { code: kind.code() },
            completion: Completion::Trapped,
            occupancy_ns: 0,
            memory_high_water_bytes: 0,
            occupancy_measurement: Metering::NotExecuted,
            execution_limit: None,
            wall_ns: 0,
            trap: Some(GuestFailure { kind, message: why }),
            grace_end: None,
            overage_ns: 0,
        }
    }

    /// Preparation enters the same metered call path as serving. A
    /// mutable borrow suffices for an unpublished, single-owner store.
    pub(super) fn initialize(
        runtime: &std::sync::Arc<super::runtime::StoreRuntime>,
        store: &mut InstanceStore<super::store::Initializing>,
        step: InitializationStep<'_>,
        budget: RemainingBudget,
    ) -> Result<SliceReport, CaptureError> {
        store.with_initializer(runtime, step, |guest, step| {
            if budget.slice_wall_ms_cap == 0 {
                return Err(CaptureError::Deadline);
            }
            if budget.spent_ns >= budget.budget_ns() {
                return Err(CaptureError::Budget { completion: None });
            }
            let entry = match step {
                InitializationStep::Runtime => Entry::InitializeRuntime,
                InitializationStep::Application => Entry::Initialize,
                InitializationStep::Resume {
                    operation, result, ..
                } => Entry::Wake(DispatchId::NONE, operation, result),
                InitializationStep::Collect => {
                    Entry::GcHint(isoplane_contracts::guest::exports::GC_HINT_SNAPSHOT)
                }
            };
            Ok(Self::private(guest, entry, budget))
        })
    }

    /// A call without a separate claim (initialization or a debugger
    /// handler following initialization) needs its own clock reading.
    pub(super) fn private(
        store: &mut PrivateStore,
        entry: Entry<'_>,
        budget: RemainingBudget,
    ) -> SliceReport {
        match clock::occupancy_nanos() {
            Ok(start) => Self::execute(store, entry, budget, start),
            Err(error) => Self::refuse(GuestTrap::ClockFailure, error.to_string()),
        }
    }

    pub(super) fn execute(
        store: &mut PrivateStore,
        entry: Entry<'_>,
        budget: RemainingBudget,
        occupancy_start_ns: u64,
    ) -> SliceReport {
        let clock_ms = match store.begin_call(entry.export_name()) {
            Ok(clock) => clock,
            Err(error) => return Self::refuse(error.kind, error.message),
        };

        let meter = Meter {
            occupancy0_ns: 0,
            wall0: None,
            occupancy_budget_ns: budget.budget_ns(),
            grace_ns: budget.grace_ns(),
            spent_ns: budget.spent_ns,
            slice_wall_cap_ns: (budget.slice_wall_ms_cap as u64).saturating_mul(1_000_000),
            check_ticks: 1,
        };

        let is_gc_hint = matches!(entry, Entry::GcHint(_));

        // The watchdog only ticks while something is hot, so this precedes
        // arming the deadline.
        let watchdog = store.watchdog();
        let hot = HotSlice::new(&watchdog);

        let wall0 = Instant::now();
        let (guest, guard) = store.arm_call(
            clock_ms,
            Meter {
                occupancy0_ns: occupancy_start_ns,
                wall0: Some(wall0),
                ..meter
            },
        );
        let returned = guest.enter(guard, entry);

        // Classification and teardown are outside the slice's occupancy meter.
        let occupancy_end_ns = interval_occupancy_ns(occupancy_start_ns);
        let (occupancy_ns, occupancy_measurement) = match occupancy_end_ns {
            Some(occupancy_ns) => (occupancy_ns, Metering::Complete),
            None => (0, Metering::Incomplete),
        };
        let wall_ns = wall0.elapsed().as_nanos() as u64;

        let evidence = store.disarm_call();
        drop(hot);

        let (status, trap) = returned.classify(&evidence);
        if trap
            .as_ref()
            .is_some_and(|trap| trap.kind == GuestTrap::StorageFault)
        {
            store.report_storage_failure();
        }

        // A `BudgetExceeded` trap comes only from the hard deadline. A slice
        // that entered grace and returned `done` is an exit; one that
        // returned `pending` parked at an await and the wake that follows
        // carries `spent_ns`, so it is not classified yet.
        let hard_kill = matches!(
            trap.as_ref().map(|t| t.kind),
            Some(GuestTrap::Occupancy | GuestTrap::Wall)
        );
        let dispatch_occupancy_ns = budget.spent_ns.saturating_add(occupancy_ns);
        // Crossing B counts as grace whether or not the epoch callback fired
        // first: a guest can return between ticks, and classifying only on
        // `grace_at_ns` would report it as an ordinary `done` with unmeasured
        // overage.
        let in_grace = evidence.entered_grace || dispatch_occupancy_ns >= budget.budget_ns();
        let completion = if hard_kill {
            Completion::BudgetKill
        } else {
            match Completion::from_status(status) {
                Completion::Done | Completion::Cancelled | Completion::Failed if in_grace => {
                    Completion::BudgetExit
                }
                other => other,
            }
        };
        let grace_end = match (hard_kill, completion) {
            (true, _) => Some(BudgetEnd::Killed),
            (false, Completion::BudgetExit) => Some(BudgetEnd::Exited),
            _ => None,
        };
        let overage_ns = if in_grace || hard_kill {
            dispatch_occupancy_ns.saturating_sub(budget.budget_ns())
        } else {
            0
        };

        // A return can cross the budget between epoch checks.
        store.end_call(
            completion,
            is_gc_hint,
            in_grace && !evidence.entered_grace && !hard_kill,
        );
        SliceReport {
            status,
            completion,
            occupancy_ns,
            occupancy_measurement,
            memory_high_water_bytes: evidence.memory_bytes,
            execution_limit: match evidence.kill {
                Some(crate::wasm_sandbox::store::context::Kill::OccupancyHard) => {
                    Some(ExecutionLimit::Occupancy)
                }
                Some(crate::wasm_sandbox::store::context::Kill::Wall) => Some(ExecutionLimit::Wall),
                None if completion == Completion::BudgetExit => Some(ExecutionLimit::Occupancy),
                None => None,
            },
            wall_ns,
            trap,
            grace_end,
            overage_ns,
        }
    }
}
