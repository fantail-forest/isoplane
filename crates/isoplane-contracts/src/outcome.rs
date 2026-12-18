use crate::identity::{InstanceId, InvocationId};

/// Final accounting for an accepted invocation, including pre-entry failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The identifier returned on acceptance, including for work that never started.
    pub invocation: InvocationId,
    /// Instance charged with execution, if one was acquired.
    pub instance: Option<InstanceId>,
    /// Terminal result independent of any HTTP status already delivered.
    pub reason: TerminalReason,
    /// How execution ended if the guest reached a budget limit.
    pub budget: Option<BudgetEnd>,
    /// Absent if any interval was unmeasurable.
    pub occupied_ns: Option<u64>,
    /// Number of guest turns recorded for this invocation.
    pub slices: u32,
}

/// The execution owner's result. Refusal does not create an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    /// No terminal record was received. Execution cannot be ruled out.
    Indeterminate,
    /// An accepted invocation reached its latest start while awaiting placement.
    Expired,
    /// The request completed or the background turn returned normally.
    Success,
    /// A trap ended execution in the sandbox.
    GuestTrap,
    /// The guest reported a failed request.
    RequestFailed,
    /// The guest reported a failed background turn.
    BackgroundFailed,
    /// The background turn returned during budget grace.
    BudgetExit,
    /// The guest acknowledged cancellation of background work.
    BackgroundCancelled,
    /// The execution work allowance ran out.
    OccupancyLimit,
    /// A slice reached its elapsed-time backstop.
    WallLimit,
    /// The request stopped after cancellation.
    RequestCancelled,
    /// Response transport failed while the invocation was active.
    TransportFailure,
    /// Placement could not obtain a usable store for this generation.
    AcquisitionFailed,
    /// Memory pressure prevented placement.
    MemoryCapacityUnavailable,
    /// All eligible instance capacity was busy.
    InstanceCapacityUnavailable,
    /// The selected store could no longer accept this entry.
    EntryRefused,
    /// An accepted invocation lost its place before guest entry.
    Shed,
    /// A contained host failure interrupted the attempt.
    HostPanic,
    /// The engine could not reliably measure guest work.
    OccupancyClockUnavailable,
    /// The engine shut down before this invocation could complete.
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
    /// Stable budget label for completion events.
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetEnd::Exited => "exited",
            BudgetEnd::Killed => "killed",
        }
    }
}
