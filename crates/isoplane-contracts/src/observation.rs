//! HTTP delivery records carry the committed status independently of
//! execution outcomes. Neither event carries request contents or guest text.

use crate::dispatch::Refusal;
use crate::identity::{
    DispatchToken, InstanceId, InvocationId, RegistrationIdentity, RequestId, TargetIdentity,
};
use crate::outcome::{BudgetEnd, TerminalReason};
use std::sync::Arc;
use std::time::Instant;

/// Stable tracing filter for redacted dispatch completions.
pub const COMPLETION_TARGET: &str = "isoplane_execution::execution_engine::completion";
/// Stable tracing filter for redacted changes of instance state.
pub const TRANSITION_TARGET: &str = "isoplane_execution::execution_engine::transition";

/// Application identity is resolved by the registration authority.
#[derive(Clone, Debug)]
pub enum ExecutionEvent {
    /// Engine admission or terminal dispatch accounting.
    Work(WorkEvent),
    /// A transport observation, including requests that never reach the engine.
    Http(HttpEvent),
}

/// An execution decision attributed to a registered deployment.
#[derive(Clone, Debug)]
pub struct WorkEvent {
    /// Retains the identity only, so a slow observer cannot delay drain.
    pub target: Arc<RegistrationIdentity>,
    /// Monotonic event time at the source, before observer intake.
    pub observed: Instant,
    /// Admission and terminal accounting can arrive in either order.
    pub phase: ExecutionPhase,
}

/// Only accepted requests and independently scheduled background work settle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionPhase {
    /// One decision per attempt, including refusals before guest entry.
    Admission {
        /// Attempt allocated at the submitting source.
        invocation: InvocationId,
        /// Acceptance transfers terminal responsibility to the engine.
        decision: Result<(), Refusal>,
    },
    /// Final totals across every slice and attributed reactor interval.
    Terminal(ExecutionMeasurement),
}

/// Instance work never borrows a request identity.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ExecutionWork {
    /// One submitted attempt, independent of its HTTP delivery.
    Invocation(InvocationId),
    /// A separately budgeted dispatch of retained instance work.
    Background(DispatchToken),
}

/// Final usage for one dispatch. Check completeness before aggregating durations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecutionMeasurement {
    /// Together with the generation, identifies one terminal record.
    pub work: ExecutionWork,
    /// Absent for work settled before an instance took ownership.
    pub instance: Option<InstanceId>,
    /// Guest or host outcome independent of HTTP status.
    pub reason: TerminalReason,
    /// Set when an execution limit determined how the dispatch ended.
    pub budget: Option<BudgetEnd>,
    /// Unknown intervals remain missing, even if a lower bound is known.
    pub occupied_ns: Option<u64>,
    /// Wall time including waits. An unusable interval stays absent.
    pub elapsed_ns: Option<u64>,
    /// Guest entries, including resumes. A pre-entry failure has none.
    pub slices: u32,
}

/// A failed offer loses one event. Execution continues without retry.
#[derive(Debug, Clone, Copy, thiserror::Error, Eq, PartialEq)]
pub enum ObservationError {
    /// No bounded intake slot was available at the time of the offer.
    #[error("observation queue full")]
    Full,
    /// The observer has sealed intake for shutdown.
    #[error("observation stopped")]
    Closed,
}

/// Implementations must return without waiting or retrying. Acceptance
/// acknowledges local intake only. Export cannot alter an execution result.
pub trait ExecutionObserver: Send + Sync + 'static {
    /// Offer one event. Success acknowledges intake only.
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
    /// Local request correlation across the entire exchange.
    pub request: RequestId,
    /// Absent if the source could not allocate an attempt.
    pub invocation: Option<InvocationId>,
    /// Set only after successful route lookup.
    pub target: Option<TargetIdentity>,
    /// Monotonic event time on the receiving host.
    pub observed: Instant,
    /// Time since receipt when the clock interval can be represented.
    pub elapsed_ns: Option<u64>,
    /// Transport progress, independent of the engine decision.
    pub phase: HttpPhase,
}

/// Observations follow the request through response body completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpPhase {
    /// The listener received the head, before resolving a destination.
    Received,
    /// The listener attempted to reserve request and delivery capacity.
    Admission {
        /// Both permits were issued. The engine may still refuse dispatch.
        accepted: bool,
    },
    /// The body ended, failed or was abandoned.
    Delivery {
        /// HTTP status already committed, including when the body later fails.
        committed: Option<u16>,
        /// The transport result at the end of body ownership.
        outcome: DeliveryOutcome,
    },
}

/// What happened to the HTTP body after the listener accepted the request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryOutcome {
    /// The body ended successfully, including an empty response.
    Complete,
    /// The body reported an error while being read.
    BodyError,
    /// Delivery was abandoned before a final body result.
    Cancelled,
}

impl DeliveryOutcome {
    /// Stable value recorded on the HTTP request span.
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::BodyError => "body_error",
            Self::Cancelled => "cancelled",
        }
    }
}

impl ExecutionMeasurement {
    /// Both occupied time and elapsed time were measurable.
    pub fn complete(&self) -> bool {
        self.occupied_ns.is_some() && self.elapsed_ns.is_some()
    }
}
