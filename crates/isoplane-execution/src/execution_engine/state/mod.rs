//! Values shared by admission, instance ownership and invocation completion.
pub(super) mod index;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod scope;

use isoplane_sandbox::wasm_sandbox::DispatchScope;
use std::sync::Arc;

use isoplane_contracts::{
    dispatch::{Cancellation, MatchDeadline, WorkPermit},
    guest::invocation::GuestDispatch,
    identity::{DispatchId, InstanceId, InvocationId, LocalTarget, Revision},
};

use super::{
    completion::{InvocationOwner, Responder, TurnRecovery},
    lifecycle::Registration,
};

/// The scheduler owns a reservation before entry and an exclusive turn
/// through guest return. Completion can only borrow the settlement phase
/// of that turn. Only the instance manager constructs these leases.
pub(super) use super::instances::InstanceLease;
pub(super) type StartLease = InstanceLease<super::instances::ReservedStart>;
pub(super) use super::instances::ExecutionLease;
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

/// A guest dispatch number has meaning only inside its own resident.
/// The operation ticket separately controls which result can be taken.
#[derive(Clone, Copy)]
pub(super) struct DispatchAddress {
    pub(super) instance: InstanceId,
    pub(super) dispatch_id: DispatchId,
}

/// Entry moves the request scope to the resident before exposing
/// the record to the scheduler. Only the live invocation keeps a responder.
pub(super) struct StartedInvocation {
    pub(super) record: GuestDispatch,
    pub(super) owner: Arc<InvocationOwner>,
    pub(super) responder: Responder,
}

/// The single owner of a request that has never entered guest code.
/// Queueing, waiting on first use and reserving a join move this whole
/// value. Only entry or final withdrawal separates the resources.
#[must_use]
pub(super) struct UnstartedInvocation {
    record: GuestDispatch,
    owner: Arc<InvocationOwner>,
    responder: Responder,
    scope: DispatchScope,
}

impl UnstartedInvocation {
    pub(super) fn new(
        record: GuestDispatch,
        owner: Arc<InvocationOwner>,
        responder: Responder,
        scope: DispatchScope,
    ) -> Self {
        Self {
            record,
            owner,
            responder,
            scope,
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

    pub(super) fn enter(
        self,
        instance: InstanceId,
        source: &'static str,
        install: impl FnOnce(
            DispatchScope,
            super::accounting::reactor::Attribution,
        ) -> isoplane_contracts::identity::OperationId,
    ) -> StartedInvocation {
        let mut record = self.record;
        self.owner.acquired(instance, source);
        record.cancel_future = install(self.scope, self.owner.attribution());
        StartedInvocation {
            record,
            owner: self.owner,
            responder: self.responder,
        }
    }

    pub(super) fn withdraw(self) -> (Arc<InvocationOwner>, Responder) {
        self.scope.close_upload();
        drop(self.scope);
        (self.owner, self.responder)
    }
}

/// The work selected on a wake. The resident retains only the last
/// selection. The scheduler decides when to alternate between them.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum WakeClass {
    #[default]
    Foreground,
    Background,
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

impl From<InvalidStart> for UnstartedCause {
    fn from(error: InvalidStart) -> Self {
        match error {
            InvalidStart::Cancelled => Self::Cancelled,
            InvalidStart::Expired => Self::Expired,
            InvalidStart::Stale => Self::Placement(PlacementError::Stale),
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

/// The checks that can fail both at queue commitment and at placement.
/// A pin remains valid across drain, independent of the current route.
#[derive(Debug)]
pub(super) enum InvalidStart {
    Cancelled,
    Expired,
    Stale,
}

impl From<InvalidStart> for PlacementError {
    fn from(error: InvalidStart) -> Self {
        match error {
            InvalidStart::Cancelled => Self::Cancelled,
            InvalidStart::Expired => Self::Expired,
            InvalidStart::Stale => Self::Stale,
        }
    }
}

/// A single pinned lookup follows the request through all of its waits.
/// Readers can check the pin but cannot transfer or spend the work permit.
pub(super) struct PlacementRequest {
    entry: Arc<Registration>,
    target: LocalTarget,
    invocation: InvocationId,
    deadline: MatchDeadline,
    cancel: Cancellation,
}

impl PlacementRequest {
    pub(super) fn new(
        entry: Arc<Registration>,
        target: LocalTarget,
        invocation: InvocationId,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Self {
        Self {
            entry,
            target,
            invocation,
            deadline,
            cancel,
        }
    }

    /// Split off the delivery signal once, before the scheduler can
    /// share this request. Placement can observe cancellation only.
    pub(super) fn into_shared(self) -> (Arc<Self>, Cancellation) {
        let cancel = self.cancel.clone();
        (Arc::new(self), cancel)
    }

    pub(super) fn check(&self) -> Result<(), InvalidStart> {
        if self.cancel.is_cancelled() {
            return Err(InvalidStart::Cancelled);
        }
        if self.deadline.expired() {
            return Err(InvalidStart::Expired);
        }
        if !self.entry.owns(&self.target) {
            return Err(InvalidStart::Stale);
        }
        Ok(())
    }

    pub(super) fn covered_by(&self, permit: &WorkPermit) -> bool {
        permit.covers(&self.target)
    }

    pub(super) fn entry(&self) -> &Arc<Registration> {
        &self.entry
    }

    pub(super) fn revision(&self) -> &Revision {
        self.target.revision()
    }

    pub(super) fn instance(&self) -> Option<InstanceId> {
        self.target.instance()
    }

    pub(super) fn invocation(&self) -> InvocationId {
        self.invocation
    }

    pub(super) async fn cancelled(&self) {
        self.cancel.cancelled().await
    }

    pub(super) fn expires(&self) -> Option<tokio::time::Instant> {
        self.deadline.instant()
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

/// How a completed host future gets back to an execution-pool thread.
pub trait ReadySignal: Send + Sync + 'static {
    fn wake(&self, ready: ReadyWork) -> ScheduleResult;
    fn schedule_background(&self, turn: BackgroundTurn) -> ScheduleResult {
        self.wake(ReadyWork::Background(turn))
    }
}

/// Bound to one instance. A retained callback can request a turn but
/// cannot consume the allowance or choose when the turn runs.
pub(in crate::execution_engine) trait RequestBackgroundTurn:
    Send + Sync + 'static
{
    fn request_turn(&self) -> bool;
}

/// A wake carries no result ownership. The operation remains in its
/// generation until a matching store claims delivery or the owner closes.
pub enum ReadyWork {
    Operation(super::operations::OperationNotice),
    /// A stream state change or a cancellation grace deadline.
    Dispatch {
        instance: InstanceId,
        dispatch: DispatchId,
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
