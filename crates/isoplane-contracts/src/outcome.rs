use crate::identity::{InstanceId, InvocationId};

/// Final accounting for an accepted invocation, including pre-entry failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub invocation: InvocationId,
    pub instance: Option<InstanceId>,
    pub reason: TerminalReason,
    pub budget: Option<BudgetEnd>,
    /// Absent if any interval was unmeasurable.
    pub occupied_ns: Option<u64>,
    pub slices: u32,
}

/// The execution owner's result. Refusal does not create an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    /// No terminal record was received. Execution cannot be ruled out.
    Indeterminate,
    Expired,
    Success,
    GuestTrap,
    RequestFailed,
    BackgroundFailed,
    BudgetExit,
    BackgroundCancelled,
    OccupancyLimit,
    WallLimit,
    RequestCancelled,
    TransportFailure,
    AcquisitionFailed,
    MemoryCapacityUnavailable,
    InstanceCapacityUnavailable,
    EntryRefused,
    /// An accepted invocation lost its place before guest entry.
    Shed,
    HostPanic,
    OccupancyClockUnavailable,
    Stopped,
    /// Another dispatch on the same instance ended it.
    InstanceDiscarded,
    /// It had not finished when the grace after its cancellation ran out.
    CancellationGraceExpired,
}

impl TerminalReason {
    /// Stable reason for completion events.
    pub fn label(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Indeterminate => "indeterminate",
            Self::Success => "success",
            Self::GuestTrap => "guest_trap",
            Self::RequestFailed => "request_failed",
            Self::BudgetExit => "budget_exit",
            Self::BackgroundFailed => "background_failed",
            Self::BackgroundCancelled => "background_cancelled",
            Self::OccupancyLimit => "occupancy_limit",
            Self::WallLimit => "execution_wall_limit",
            Self::RequestCancelled => "request_cancelled",
            Self::TransportFailure => "transport_failure",
            Self::AcquisitionFailed => "acquisition_failed",
            Self::MemoryCapacityUnavailable => "memory_capacity_unavailable",
            Self::InstanceCapacityUnavailable => "instance_capacity_unavailable",
            Self::EntryRefused => "entry_refused",
            Self::Shed => "queue_unavailable",
            Self::HostPanic => "host_panic",
            Self::OccupancyClockUnavailable => "occupancy_clock_unavailable",
            Self::Stopped => "cell_stopped",
            Self::InstanceDiscarded => "instance_discarded",
            Self::CancellationGraceExpired => "cancellation_grace_expired",
        }
    }
}

/// How a budget ended the invocation, independent of its limiting clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetEnd {
    /// Entered grace and returned before a kill check.
    Exited,
    /// A check observed B+G or more; terminated without unwinding and discarded.
    Killed,
}

impl BudgetEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetEnd::Exited => "exited",
            BudgetEnd::Killed => "killed",
        }
    }
}
