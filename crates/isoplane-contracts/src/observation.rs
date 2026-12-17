//! Trusted execution events. HTTP status, arbitrary guest text, request
//! headers, private bindings and host error strings have no place here.

use crate::dispatch::Refusal;
use crate::identity::{InstanceId, InvocationId, RegistrationId, Revision};
use crate::outcome::{BudgetEnd, TerminalReason};
use std::time::Instant;

/// Stable tracing filters for the two redacted execution events exported
/// by standalone installations. The target is independent of the module
/// that happens to emit an event.
pub const COMPLETION_TARGET: &str = "isoplane_execution::execution_engine::completion";
pub const TRANSITION_TARGET: &str = "isoplane_execution::execution_engine::transition";

/// Application identity is resolved by the registration authority.
#[derive(Clone, Debug)]
pub enum ExecutionEvent {
    Work(WorkEvent),
    Http(HttpEvent),
}

#[derive(Clone, Debug)]
pub struct WorkEvent {
    pub revision: Revision,
    pub registration: RegistrationId,
    pub observed: Instant,
    pub phase: ExecutionPhase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionPhase {
    Admission {
        invocation: InvocationId,
        decision: Result<(), Refusal>,
    },
    Terminal(ExecutionMeasurement),
}

/// Instance work never borrows a request identity.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ExecutionWork {
    Invocation(InvocationId),
    Background(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecutionMeasurement {
    pub work: ExecutionWork,
    pub instance: Option<InstanceId>,
    pub reason: TerminalReason,
    pub budget: Option<BudgetEnd>,
    /// Unknown intervals remain missing, even if a lower bound is known.
    pub occupied_ns: Option<u64>,
    pub elapsed_ns: Option<u64>,
    pub slices: u32,
}

#[derive(Debug, Clone, Copy, thiserror::Error, Eq, PartialEq)]
pub enum ObservationError {
    #[error("observation queue full")]
    Full,
    #[error("observation stopped")]
    Closed,
}

/// Implementations must return without waiting or retrying. Acceptance
/// acknowledges local intake only. Export cannot alter an execution result.
pub trait ExecutionObserver: Send + Sync + 'static {
    fn try_record(&self, event: ExecutionEvent) -> Result<(), ObservationError>;
}

impl ExecutionObserver for tokio::sync::mpsc::Sender<ExecutionEvent> {
    fn try_record(&self, event: ExecutionEvent) -> Result<(), ObservationError> {
        self.try_send(event).map_err(|failure| match failure {
            tokio::sync::mpsc::error::TrySendError::Closed(_) => ObservationError::Closed,
            tokio::sync::mpsc::error::TrySendError::Full(_) => ObservationError::Full,
        })
    }
}

/// Host generated identity. No URI, host, header or body crosses this boundary.
#[derive(Clone, Debug)]
pub struct HttpEvent {
    pub request: u128,
    pub invocation: Option<InvocationId>,
    pub target: Option<(Revision, RegistrationId)>,
    pub observed: Instant,
    pub elapsed_ns: Option<u64>,
    pub phase: HttpPhase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpPhase {
    Received,
    Admission {
        accepted: bool,
    },
    Delivery {
        committed: Option<u16>,
        outcome: DeliveryOutcome,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryOutcome {
    Complete,
    BodyError,
    Cancelled,
}

impl DeliveryOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::BodyError => "body_error",
            Self::Cancelled => "cancelled",
        }
    }
}

impl ExecutionMeasurement {
    pub fn complete(&self) -> bool {
        self.occupied_ns.is_some() && self.elapsed_ns.is_some()
    }
}
