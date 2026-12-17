use isoplane_contracts::guest::status::PollStatus;

use isoplane_contracts::guest::{invocation::DispatchRecord, result::ResultRecord};

/// A refusal before transfer of guest work. Only a busy store can be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EntryError {
    #[error("the store was discarded")]
    Discarded,
    #[error("another call owns this store")]
    Busy,
    #[error("the worker occupancy clock is unavailable")]
    ClockUnavailable,
}

/// The execution owner selects an entry and supplies the remaining budget.
/// A wake retains the dispatch to which the completed operation belongs.
pub enum SliceEntry<'work> {
    Start(&'work DispatchRecord),
    /// Instance work uses the guest's reserved background dispatch.
    Background {
        operation: u64,
        result: &'work ResultRecord,
    },
    Resume {
        dispatch: u64,
        operation: u64,
        result: &'work ResultRecord,
    },
}

/// How a slice ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Completion {
    Done,
    /// The dispatch cooperatively cancelled, leaving a reusable instance.
    Cancelled,
    /// An application exception failed the dispatch, leaving a reusable instance.
    Failed,
    /// Returned `pending`: empty stack, futures registered.
    Parked,
    /// Guest fault. The instance is discarded.
    Trapped,
    /// Still executing at B+G and terminated without unwinding. The instance
    /// is discarded: its memory is a state no execution produced.
    BudgetKill,
    /// Entered grace and returned inside it. The dispatch still fails, but
    /// nothing was killed: the instance is consistent and stays.
    BudgetExit,
}

impl Completion {
    pub fn from_status(s: PollStatus) -> Self {
        match s {
            PollStatus::Done { .. } => Completion::Done,
            PollStatus::Cancelled => Completion::Cancelled,
            PollStatus::Failed => Completion::Failed,
            PollStatus::Pending => Completion::Parked,
            PollStatus::Trapped { .. } => Completion::Trapped,
        }
    }
    /// Whether the instance may be reused.
    pub fn instance_survives(self) -> bool {
        matches!(
            self,
            Completion::Done
                | Completion::Cancelled
                | Completion::Failed
                | Completion::Parked
                | Completion::BudgetExit
        )
    }
}

/// A dispatch's worker-occupancy allowance, counted across all of its slices.
///
/// Reaching the occupancy budget (B) requests cancellation once grace can
/// begin. A check that observes occupancy at or beyond the budget plus its
/// grace period (B+G) terminates the slice without unwinding. The checks run
/// on epoch ticks and are best effort: scheduler delays can skip grace or
/// delay termination past B+G.
#[derive(Debug, Clone, Copy)]
pub struct RemainingBudget {
    pub occupancy_ms: u32,
    /// Independent elapsed-time cap for one slice, including debugger sessions.
    pub slice_wall_ms_cap: u32,
    /// Worker occupancy burned by earlier slices of the same dispatch, so a guest
    /// that parks inside grace comes back with the remainder of G rather than
    /// a fresh one.
    pub spent_ns: u64,
}

impl Default for RemainingBudget {
    /// The budget for host-initiated slices, such as the pre-capture GC hint.
    fn default() -> Self {
        Self {
            occupancy_ms: 50,
            slice_wall_ms_cap: 30_000,
            spent_ns: 0,
        }
    }
}

impl RemainingBudget {
    pub fn budget_ns(self) -> u64 {
        (self.occupancy_ms as u64).saturating_mul(1_000_000)
    }

    /// G. The floor matters more than the fraction: a tenth of a small budget
    /// is a couple of epoch ticks, not enough for a managed runtime to notice,
    /// unwind and return.
    pub fn grace_ns(self) -> u64 {
        (self.budget_ns() / 10).max(GRACE_FLOOR_NS)
    }

    /// The budget for a later slice of a dispatch that has already burned
    /// `spent_ns`.
    pub fn after(self, spent_ns: u64) -> Self {
        Self { spent_ns, ..self }
    }
}

/// The floor on the grace window.
pub const GRACE_FLOOR_NS: u64 = 2_000_000;

/// Minimum nominal epoch ticks within the smallest grace window.
/// Scheduling delays can still prevent grace delivery.
pub const MIN_GRACE_TICKS: u64 = 4;

// Grace is delivered by epoch ticks, so the watchdog's tick has to fit the
// minimum number of them inside the smallest grace window.
const _: () = assert!(
    GRACE_FLOOR_NS / (crate::wasm_sandbox::entry::watchdog::EPOCH_TICK_US * 1_000)
        >= MIN_GRACE_TICKS
);

pub use isoplane_contracts::outcome::BudgetEnd;

/// Whether a returned occupancy value accounts for the entire slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metering {
    /// Both clock readings succeeded.
    Complete,
    /// No slice was attempted.
    NotExecuted,
    /// The occupancy value is only a known floor; the end reading was unavailable.
    Incomplete,
}

/// The existing execution bound that ended this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionLimit {
    /// Worker occupancy exhausted its budget, including any grace.
    Occupancy,
    /// The slice's wall-clock backstop fired.
    Wall,
}

/// The result of one slice: a synchronous call into the guest.
#[derive(Debug, Clone)]
pub struct SliceReport {
    pub status: PollStatus,
    pub completion: Completion,
    /// Linear memory can only grow. Report its size before releasing or
    /// poisoning the guest, including on a trap.
    pub memory_high_water_bytes: u64,
    /// Worker occupancy over this slice, overage included. The compute meter.
    pub occupancy_ns: u64,
    /// Completeness of the occupancy floor above.
    pub occupancy_measurement: Metering,
    /// Typed discriminator for a budget or wall backstop outcome.
    pub execution_limit: Option<ExecutionLimit>,
    /// Elapsed time for diagnostics, separate from occupied-worker time.
    pub wall_ns: u64,
    pub trap: Option<TrapInfo>,
    /// `Some` when this slice ended a dispatch that entered grace.
    pub grace_end: Option<BudgetEnd>,
    /// Worker occupancy burned past B, broken out so the meter can report it apart
    /// from the budget.
    pub overage_ns: u64,
}

#[derive(Debug, Clone)]
pub struct TrapInfo {
    pub kind: TrapKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapKind {
    /// The kill at B+G. An exit inside grace is a return, not a trap.
    BudgetExceeded,
    /// Guest called `abort` or panicked.
    GuestPanic,
    /// Bounds check, bad indirect call, unreachable.
    Sandbox,
    /// Linear memory could not grow within the configured memory ceiling.
    OutOfMemory,
    /// An undeclared import, or a forbidden one inside the init sandbox.
    CapabilityViolation,
    /// A call into an instance a previous kill or trap discarded.
    Discarded,
    /// A host occupancy clock read failed, so execution could not enforce its budget.
    OccupancyClockUnavailable,
    /// Storage beneath the instance's mapped template failed a read: the
    /// platform's fault, not the guest's.
    StorageFault,
    Other,
}

impl TrapKind {
    pub fn tenant_code(self) -> &'static str {
        match self {
            TrapKind::BudgetExceeded => "budget_exceeded",
            TrapKind::GuestPanic => "guest_panic",
            TrapKind::Sandbox => "sandbox_violation",
            TrapKind::OutOfMemory => "out_of_memory",
            TrapKind::CapabilityViolation => "capability_violation",
            TrapKind::Discarded => "discarded",
            TrapKind::OccupancyClockUnavailable => "occupancy_clock_unavailable",
            TrapKind::StorageFault => "storage_fault",
            TrapKind::Other => "trap",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_is_the_larger_of_two_milliseconds_and_a_tenth_of_the_budget() {
        assert_eq!(
            RemainingBudget::default().grace_ns(),
            5_000_000,
            "a tenth of the 50 ms default dominates the floor"
        );
        let small = RemainingBudget {
            occupancy_ms: 5,
            ..RemainingBudget::default()
        };
        assert_eq!(
            small.grace_ns(),
            2_000_000,
            "a tenth of 5 ms is below the floor, so the floor applies"
        );
        let large = RemainingBudget {
            occupancy_ms: 300_000,
            ..RemainingBudget::default()
        };
        assert_eq!(
            large.grace_ns(),
            30_000_000_000,
            "G scales with B above the floor rather than sitting at it"
        );
    }

    #[test]
    fn configured_occupancy_budgets_get_a_deliverable_grace_window() {
        let tick_ns = crate::wasm_sandbox::entry::watchdog::EPOCH_TICK_US * 1_000;
        for occupancy_ms in [1, 100, 30_000, 300_000] {
            let b = RemainingBudget {
                occupancy_ms,
                ..RemainingBudget::default()
            };
            let g = b.grace_ns();
            assert!(
                g / tick_ns >= MIN_GRACE_TICKS,
                "a {} ms budget gives G = {g} ns, only {} epoch tick(s) at {tick_ns} \
                 ns; a dispatch with this budget could reach B+G before grace could be opened",
                b.occupancy_ms,
                g / tick_ns,
            );
        }
    }
}
