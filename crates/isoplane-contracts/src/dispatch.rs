use crate::identity::{DispatchBinding, InvocationId, InvocationTarget, LocalTarget};
use crate::outcome::{Outcome, TerminalReason};
use crate::streams::{HttpHead, Reply, StreamError, Upload};
use async_trait::async_trait;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;
use tokio::sync::oneshot;
pub use tokio_util::sync::CancellationToken as Cancellation;

/// One source admission charge for one lookup. Moving the permit transfers
/// the release obligation. Neither the charge nor its binding can be cloned.
#[must_use = "dropping the permit returns work capacity to the source"]
pub struct WorkPermit {
    lookup: DispatchBinding,
    _charge: Box<dyn Send + Sync>,
}

impl WorkPermit {
    /// Bind the admission charge to this lookup and release it when the permit drops.
    pub fn hold(target: &InvocationTarget, charge: Box<dyn Send + Sync>) -> Self {
        Self {
            lookup: target.binding(),
            _charge: charge,
        }
    }

    /// A different lookup cannot spend the charge, even for the same revision.
    pub fn covers(&self, target: &LocalTarget) -> bool {
        target.matches(&self.lookup)
    }
}

/// Source-neutral work and its single execution permit.
pub struct Invocation {
    /// Stable through lookup, matching, guest entry and terminal accounting.
    pub id: InvocationId,
    /// Released by the execution owner at settlement or by refusal.
    pub permit: WorkPermit,
    /// The accepted owner receives the input by value.
    pub payload: Payload,
}

/// Each kind owns its own input. HTTP is currently the only ingress source.
pub enum Payload {
    /// A request with separate metadata and body ownership.
    Http {
        /// Method, path and headers as admitted by the source.
        head: HttpHead,
        /// The request body stays lazy until guest code asks for bytes.
        upload: Upload,
    },
}

impl Invocation {
    /// Transfer the HTTP input, never the client's response transport.
    pub fn http(id: InvocationId, head: HttpHead, upload: Upload, permit: WorkPermit) -> Self {
        Self {
            id,
            permit,
            payload: Payload::Http { head, upload },
        }
    }
}

/// Latest permitted start, independent of execution and transport budgets.
#[derive(Clone, Copy, Debug, Default)]
pub enum MatchDeadline {
    /// The source sets no placement deadline. Cancellation still applies.
    #[default]
    None,
    /// Refuse or expire work that has yet to start at this instant.
    At(Instant),
}

impl MatchDeadline {
    /// The same latest start applies at admission and while reserving capacity.
    pub fn instant(self) -> Option<tokio::time::Instant> {
        match self {
            Self::None => None,
            Self::At(at) => Some(at.into()),
        }
    }

    /// Compare using the clock that drives the placement waits.
    pub fn expired(self) -> bool {
        self.instant()
            .is_some_and(|at| tokio::time::Instant::now() >= at)
    }
}

/// HTTP retry hint for both source shedding and host execution capacity.
pub const OVERLOAD_RETRY_SECONDS: &str = "1";

/// The engine did not accept this submission. No guest code ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The caller cannot use the target owner.
    #[error("caller is not authorized for the target")]
    Forbidden,
    /// The caller withdrew the invocation before acceptance.
    #[error("caller cancelled before admission")]
    Cancelled,
    /// The latest permitted start elapsed during admission.
    #[error("latest start elapsed")]
    Expired,
    /// The target generation is unknown to this dispatcher.
    #[error("registration no longer available")]
    StaleTarget,
    /// The route is temporarily refusing calls after repeated failures.
    #[error("route breaker open")]
    BreakerOpen,
    /// The breaker cannot track another route.
    #[error("route breaker tracking limit reached")]
    BreakerCapacity,
    /// The attempt lacks capacity bound to this target lookup.
    #[error("execution capacity unavailable")]
    Capacity,
    /// The scheduler has no place for this attempt.
    #[error("execution queue full")]
    Overloaded,
    /// The engine stopped or could not allocate an invocation owner.
    #[error("engine unavailable before admission")]
    Unavailable,
}

/// Submit the one attempt authorized by a resolved target.
#[async_trait]
pub trait InvocationDispatcher: Send + Sync + 'static {
    /// Transfer the payload and work permit. Success is the admission decision,
    /// even if placement subsequently fails or the caller disconnects.
    async fn dispatch(
        &self,
        target: InvocationTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal>;
}

type ReplyFuture = Pin<Box<dyn Future<Output = Result<Reply, StreamError>> + Send>>;

/// Admission receipt with independent response and terminal receivers.
#[must_use = "dropping an unread receipt cancels delivery"]
pub struct Accepted {
    id: InvocationId,
    response: Option<ReplyFuture>,
    outcome: oneshot::Receiver<Outcome>,
}

impl Accepted {
    /// Keep the sender with the execution owner through final accounting.
    pub fn new(
        id: InvocationId,
        response: impl Future<Output = Result<Reply, StreamError>> + Send + 'static,
        outcome: oneshot::Receiver<Outcome>,
    ) -> Self {
        Self {
            id,
            response: Some(Box::pin(response)),
            outcome,
        }
    }
    /// Identifies this attempt independently of the selected revision.
    pub fn id(&self) -> InvocationId {
        self.id
    }
    /// Take the reply once. Dropping the reader before delivery cancels the request.
    pub async fn reply(&mut self) -> Result<Option<Reply>, StreamError> {
        match self.response.take() {
            Some(read) => read.await.map(Some),
            None => Ok(None),
        }
    }
    /// Await final accounting, releasing an unclaimed response first.
    pub async fn finish(mut self) -> Outcome {
        self.response.take();
        self.outcome.await.unwrap_or(Outcome {
            invocation: self.id,
            instance: None,
            reason: TerminalReason::Indeterminate,
            budget: None,
            occupied_ns: None,
            slices: 0,
        })
    }
}
