//! Values shared by admission, instance ownership and invocation completion.
pub(super) mod index;
pub(super) mod scope;

use isoplane_sandbox::wasm_sandbox::DispatchScope;
use std::sync::Arc;

use isoplane_contracts::{
    dispatch::Refusal,
    guest::invocation::DispatchRecord,
    identity::{InstanceId, LocalTarget, Revision},
};

use super::{
    completion::{InvocationOwner, Responder, TurnRecovery},
    instances::ProvisionalStore,
    lifecycle::Registration,
};

/// The scheduler owns a reservation before entry and an exclusive turn
/// through guest return. Completion can only borrow the settlement phase
/// of that turn. Only the instance manager constructs these leases.
pub(super) use super::instances::InstanceLease;
pub(super) type StartLease = InstanceLease<super::instances::ReservedStart>;
pub(super) type ExecutionLease<'a> = InstanceLease<super::instances::resident::Exclusive<'a>>;
pub(super) type SettlementLease<'a> = InstanceLease<super::instances::Settling<'a>>;

/// A registration check cannot publish a revision or retire a generation.
/// A missing right is distinct from an ownership mismatch so admission
/// can apply the caller's cancellation and deadline in the correct order.
pub(super) trait RegisteredTargets: Send + Sync {
    fn resolve(&self, target: &LocalTarget) -> TargetMatch;
}

pub(super) enum TargetMatch {
    Pinned(Arc<Registration>),
    WrongOwner,
    Missing,
}

pub(super) enum AdmissionRejection {
    Queue(Refusal),
    Breaker(Refusal),
}
impl AdmissionRejection {
    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::Queue(Refusal::Capacity) => "capacity",
            Self::Queue(Refusal::Cancelled) => "request_cancelled",
            Self::Queue(Refusal::Expired) => "expired",
            Self::Queue(Refusal::Forbidden) => "forbidden",
            Self::Queue(Refusal::StaleTarget) => "stale_target",
            Self::Queue(_) => "queue_unavailable",
            Self::Breaker(Refusal::BreakerOpen) => "breaker_open",
            Self::Breaker(Refusal::BreakerCapacity) => "breaker_capacity",
            Self::Breaker(_) => "breaker_unavailable",
        }
    }
}

/// A guest dispatch number has meaning only inside its own resident.
/// The operation ticket separately controls which result can be taken.
#[derive(Clone, Copy)]
pub(super) struct DispatchAddress {
    pub(super) instance: InstanceId,
    pub(super) dispatch_id: u64,
}

/// Entry moves the request scope to the resident before exposing
/// the record to the scheduler. Only the live invocation keeps a responder.
pub(super) struct StartedInvocation {
    pub(super) record: DispatchRecord,
    pub(super) owner: Arc<InvocationOwner>,
    pub(super) responder: Responder,
}

/// The single owner of a request that has never entered guest code.
/// Queueing, waiting on first use and reserving a join move this whole
/// value. Only entry or final withdrawal separates the resources.
#[must_use]
pub(super) struct UnstartedInvocation {
    record: DispatchRecord,
    owner: Arc<InvocationOwner>,
    responder: Responder,
    scope: DispatchScope,
    restored: Option<ProvisionalStore>,
}

impl UnstartedInvocation {
    pub(super) fn new(
        record: DispatchRecord,
        owner: Arc<InvocationOwner>,
        responder: Responder,
        scope: DispatchScope,
    ) -> Self {
        Self {
            record,
            owner,
            responder,
            scope,
            restored: None,
        }
    }

    pub(super) fn owner(&self) -> &Arc<InvocationOwner> {
        &self.owner
    }

    pub(super) fn revision(&self) -> &Revision {
        self.owner.registration().revision()
    }

    pub(super) fn recovery(&self) -> TurnRecovery {
        TurnRecovery::start(self.owner.clone(), self.responder.clone())
    }

    pub(super) fn hold_restored(&mut self, store: ProvisionalStore) {
        self.restored = Some(store);
    }

    pub(super) fn take_restored(&mut self) -> Option<ProvisionalStore> {
        self.restored.take()
    }

    pub(super) fn enter(
        self,
        destination: &scope::InstanceExecution,
        source: &'static str,
    ) -> StartedInvocation {
        let mut record = self.record;
        self.owner.acquired(destination.instance(), source);
        record.cancel_future = destination.start_request(self.scope, self.owner.clone());
        StartedInvocation {
            record,
            owner: self.owner,
            responder: self.responder,
        }
    }

    /// Refusal consumes a provisional submission. It releases the ticket
    /// without breaker feedback and creates no accepted terminal outcome.
    pub(super) fn reject(self, reason: AdmissionRejection) {
        let (owner, responder) = self.withdraw();
        responder.reject(owner, reason);
    }

    pub(super) fn withdraw(self) -> (Arc<InvocationOwner>, Responder) {
        drop(self.restored);
        self.scope.close_upload();
        drop(self.scope);
        (self.owner, self.responder)
    }
}

/// The producer has retained the result separately. Coalescing never
/// discards it or allocates a second place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleResult {
    Queued,
    Coalesced,
    Stale,
    Stopped,
}

pub(super) enum UnstartedCause {
    Placement(PlacementError),
    Shed,
    Cancelled,
    Expired,
    HostStop,
}

impl From<isoplane_contracts::dispatch::Refusal> for UnstartedCause {
    fn from(refusal: isoplane_contracts::dispatch::Refusal) -> Self {
        use isoplane_contracts::dispatch::Refusal;
        match refusal {
            Refusal::Cancelled => Self::Cancelled,
            Refusal::Expired => Self::Expired,
            Refusal::Overloaded => Self::Shed,
            _ => Self::HostStop,
        }
    }
}

/// The failed acquisition, retained across the final bounded join attempt.
/// Accepted owners cannot turn a placement failure back into an admission refusal.
#[derive(Debug, thiserror::Error)]
pub(super) enum PlacementError {
    #[error("the pinned generation or instance is not available")]
    Stale,
    #[error("first activation did not select the deployment")]
    Selection(#[source] isoplane_contracts::lifecycle::LifecycleError),
    #[error("host reservation panicked")]
    HostPanic,
    #[error("execution stopped")]
    Stopped,
    #[error("request cancelled")]
    Cancelled,
    #[error("latest start reached")]
    Expired,
    #[error("instance capacity exhausted")]
    Busy,
    #[error("residency denied by memory pressure")]
    Pressure,
    #[error("failed to activate the application")]
    Activation(#[source] isoplane_sandbox::wasm_sandbox::ActivationError),
    #[error("instance identifiers exhausted")]
    IdentifiersExhausted,
    #[error("capacity provider unavailable")]
    CapacityUnavailable,
    #[error("instance settings unavailable")]
    Settings(#[from] isoplane_contracts::identity::SettingsError),
}

pub(super) mod artifacts;

pub(super) mod tasks;

/// The source after lifecycle verification. Only a candidate needs a
/// first-use decision, and only a prior selection can prefetch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RegistrationMode {
    Candidate,
    Selected,
    #[cfg(feature = "local-debug")]
    Debug,
}

/// Immutable information for one accepted placement. The consumed local
/// right is retained through settlement. Clones confer no dispatch authority.
pub(super) struct PlacementRequest {
    pub(super) entry: Arc<Registration>,
    pub(super) target: Arc<isoplane_contracts::identity::LocalTarget>,
    pub(super) invocation: isoplane_contracts::identity::InvocationId,
    pub(super) deadline: isoplane_contracts::dispatch::MatchDeadline,
    pub(super) cancel: isoplane_contracts::dispatch::Cancellation,
}

impl PlacementRequest {
    pub(super) fn expires(&self) -> Option<tokio::time::Instant> {
        use isoplane_contracts::dispatch::MatchDeadline;
        match self.deadline {
            MatchDeadline::None => None,
            MatchDeadline::At(at) => Some(at.into()),
        }
    }
}

/// A pressure victim can ask for a whole batch of places. Publishing or
/// dropping the returned right resolves that reservation exactly once.
pub(super) enum ReturnError {
    Full,
    Closed,
}
pub(super) struct ReturnReservation(Box<dyn FnOnce(Vec<UnstartedInvocation>) + Send>);
impl ReturnReservation {
    pub(super) fn new(publish: impl FnOnce(Vec<UnstartedInvocation>) + Send + 'static) -> Self {
        Self(Box::new(publish))
    }
    pub(super) fn publish(self, jobs: Vec<UnstartedInvocation>) {
        (self.0)(jobs)
    }
}
pub(super) type ReserveReturns =
    Box<dyn Fn(usize) -> Result<ReturnReservation, ReturnError> + Send + Sync>;

/// A wake carries no result ownership. The operation remains in its
/// generation until a matching store claims delivery or the owner closes.
pub enum ReadyWork {
    Operation(super::operations::OperationNotice),
    /// A stream state change or a cancellation grace deadline.
    Dispatch {
        instance: InstanceId,
        dispatch: u64,
    },
    Background(BackgroundTurn),
}

pub struct BackgroundTurn(pub(in crate::execution_engine) InstanceId);

impl ReadyWork {
    pub fn instance(&self) -> InstanceId {
        match self {
            Self::Operation(notice) => notice.instance(),
            Self::Dispatch { instance, .. } => *instance,
            Self::Background(turn) => turn.0,
        }
    }
}
