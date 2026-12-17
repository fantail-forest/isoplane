//! One call with a frozen clock and the budget supplied by the scheduler.
pub(crate) mod clock;
mod faults;
pub(crate) mod watchdog;

use crate::wasm_sandbox::api::{
    BudgetEnd, Completion, EntryError, ExecutionLimit, Metering, RemainingBudget, SliceEntry,
    SliceReport, TrapInfo, TrapKind,
};
use crate::wasm_sandbox::guest::GuestInterface;
use crate::wasm_sandbox::store::{
    context::{Meter, Reentrancy},
    InstanceStore, StoreGuard, UnsharedStore,
};
use clock::interval_occupancy_ns;
use faults::{classify, trap_code_of_kind, trap_kind_of_code};
use isoplane_contracts::guest::invocation::DispatchRecord;
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_contracts::guest::status::PollStatus;
use std::time::Instant;

pub(crate) enum Entry<'a> {
    Handle(&'a DispatchRecord),
    /// The dispatch the slice runs, the completed future and its result.
    Wake(u64, u64, &'a ResultRecord),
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
            SliceEntry::Background { operation, result } => Self::Wake(
                isoplane_contracts::guest::invocation::INSTANCE_WORK,
                operation,
                result,
            ),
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
                TrapKind::Discarded,
                "store revoked before guest entry".into(),
            );
        }
        let report = permit.guard.execute(call, budget);
        if !report.completion.instance_survives() || permit.guard.has_trap() {
            permit.guard.poison();
        }
        report
    }

    pub(super) fn refuse(kind: TrapKind, why: String) -> SliceReport {
        SliceReport {
            status: PollStatus::Trapped {
                code: trap_code_of_kind(kind),
            },
            completion: Completion::Trapped,
            occupancy_ns: 0,
            memory_high_water_bytes: 0,
            occupancy_measurement: Metering::NotExecuted,
            execution_limit: None,
            wall_ns: 0,
            trap: Some(TrapInfo { kind, message: why }),
            grace_end: None,
            overage_ns: 0,
        }
    }

    /// Initialization owns a private store. It needs no serving loan,
    /// but must obtain its clock before beginning a platform slice.
    pub(super) fn private(
        store: &mut UnsharedStore,
        entry: Entry<'_>,
        budget: RemainingBudget,
    ) -> SliceReport {
        match clock::occupancy_nanos() {
            Ok(start) => Self::execute(store, entry, budget, start),
            Err(error) => Self::refuse(TrapKind::OccupancyClockUnavailable, error.to_string()),
        }
    }

    pub(super) fn execute(
        store: &mut UnsharedStore,
        entry: Entry<'_>,
        budget: RemainingBudget,
        occupancy_start_ns: u64,
    ) -> SliceReport {
        if let Some(why) = store.discarded {
            return Self::refuse(
                TrapKind::Discarded,
                format!(
                    "`{}` called on a discarded instance, discarded because {why}",
                    entry.export_name()
                ),
            );
        }
        let engine = store.engine.clone();
        let live = &mut store.live;

        // A reentrant call would corrupt the meter and the frozen clock.
        let depth = live.store.data().wasm_depth;
        if depth != 0 {
            let e: anyhow::Error = Reentrancy { depth }.into();
            return Self::refuse(TrapKind::Other, format!("{e}"));
        }

        let clock_ms = live
            .store
            .data_mut()
            .bindings
            .as_mut()
            .map(|b| {
                // SECURITY: fixes what the guest observes for the whole slice;
                // see `PlatformServices::begin_slice`.
                b.begin_slice();
                b.slice_clock_ms()
            })
            .unwrap_or(0);

        let meter = Meter {
            occupancy0_ns: 0,
            wall0: None,
            occupancy_budget_ns: budget.budget_ns(),
            grace_ns: budget.grace_ns(),
            spent_ns: budget.spent_ns,
            slice_wall_cap_ns: (budget.slice_wall_ms_cap as u64).saturating_mul(1_000_000),
            check_ticks: 1,
        };

        // A gc hint runs on a parked instance immediately before capture and
        // must not clear the park state.
        let is_gc_hint = matches!(entry, Entry::GcHint(_));

        // The watchdog only ticks while something is hot, so this precedes
        // arming the deadline.
        let hot = HotSlice::new(engine.watchdog.shared());

        let wall0 = Instant::now();
        live.store.data_mut().begin_slice(
            clock_ms,
            Meter {
                occupancy0_ns: occupancy_start_ns,
                wall0: Some(wall0),
                ..meter
            },
        );
        live.store.set_epoch_deadline(meter.check_ticks);

        let raw = GuestInterface::enter(live, entry);

        // Classification and teardown are outside the slice's occupancy meter.
        let occupancy_end_ns = interval_occupancy_ns(occupancy_start_ns);
        let (occupancy_ns, occupancy_measurement) = match occupancy_end_ns {
            Some(occupancy_ns) => (occupancy_ns, Metering::Complete),
            None => (0, Metering::Incomplete),
        };
        let wall_ns = wall0.elapsed().as_nanos() as u64;

        live.store.set_epoch_deadline(u64::MAX / 2);
        drop(hot);

        let (status, trap) = match raw {
            Ok(v) => {
                let status = PollStatus::decode(v);
                let trap = match status {
                    PollStatus::Trapped { code } => Some(TrapInfo {
                        kind: trap_kind_of_code(code),
                        message: format!("guest returned trapped({code:?})"),
                    }),
                    _ => None,
                };
                (status, trap)
            }
            Err(e) => {
                let info = classify(live, &e);
                (
                    PollStatus::Trapped {
                        code: trap_code_of_kind(info.kind),
                    },
                    Some(info),
                )
            }
        };

        // Host code that read failed storage beneath this instance saw zeros in
        // its place, so whatever the slice returned was computed from memory the
        // instance does not hold.
        #[cfg(target_os = "linux")]
        let (status, trap) = if live
            .storage
            .as_ref()
            .is_some_and(crate::wasm_sandbox::image::fault::Watch::faulted)
        {
            (
                PollStatus::Trapped {
                    code: trap_code_of_kind(TrapKind::StorageFault),
                },
                Some(TrapInfo {
                    kind: TrapKind::StorageFault,
                    message: "host code read this instance's memory after the template storage \
                              beneath it failed"
                        .to_string(),
                }),
            )
        } else {
            (status, trap)
        };
        if trap
            .as_ref()
            .is_some_and(|trap| trap.kind == TrapKind::StorageFault)
        {
            store.template.fail_storage();
        }

        let violation = live.store.data().violation;
        let grace_at_ns = live.store.data().grace_at_ns;

        // A `BudgetExceeded` trap comes only from the hard deadline. A slice
        // that entered grace and returned `done` is an exit; one that
        // returned `pending` parked at an await and the wake that follows
        // carries `spent_ns`, so it is not classified yet.
        let hard_kill = matches!(
            trap.as_ref().map(|t| t.kind),
            Some(TrapKind::BudgetExceeded)
        );
        let dispatch_occupancy_ns = budget.spent_ns.saturating_add(occupancy_ns);
        // Crossing B counts as grace whether or not the epoch callback fired
        // first: a guest can return between ticks, and classifying only on
        // `grace_at_ns` would report it as an ordinary `done` with unmeasured
        // overage.
        let in_grace = grace_at_ns.is_some() || dispatch_occupancy_ns >= budget.budget_ns();
        if let Some(bindings) = live.store.data_mut().bindings.as_mut() {
            // A slice can cross B between epoch ticks, so grace is entered here
            // when no tick entered it. A kill has nothing left to cancel.
            if in_grace && grace_at_ns.is_none() && !hard_kill {
                bindings.enter_grace();
            }
            bindings.end_slice();
        }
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

        if !(is_gc_hint && completion.instance_survives()) {
            store.last = Some(completion);
        }
        store.last_violation = violation;
        if !completion.instance_survives() {
            store.discarded = Some(match completion {
                Completion::BudgetKill => {
                    "it was still executing at the B+G hard deadline and was terminated without \
                     unwinding"
                }
                _ => "it trapped; traps are never retried on the same memory",
            });
        }

        SliceReport {
            status,
            completion,
            occupancy_ns,
            occupancy_measurement,
            memory_high_water_bytes: live.memory.data_size(&live.store) as u64,
            execution_limit: match live.store.data().kill {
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
