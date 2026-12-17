//! Values shared by admission, instance ownership and invocation completion.
pub(super) mod index;
pub(super) mod scope;

use super::*;

/// The executor's bookkeeping for one resident instance.
pub(super) struct Resident {
    pub(super) slot: Arc<ResidentInstance>,
    pub(super) module: Revision,
    pub(super) registration: Arc<Registration>,
}

pub(super) struct InFlight {
    /// A request slot stays charged across parks. Instance work owns no slot.
    pub(super) _request: Option<isoplane_contracts::capacity::CapacityLease>,
    pub(super) dispatch_id: u64,
    pub(super) responder: Option<crate::execution_engine::admission::request::Responder>,
    pub(super) completion: Arc<InvocationOwner>,
}

pub(crate) struct HttpExchange {
    pub(crate) dispatch_permit: Box<dyn Send + Sync>,
    pub(crate) response: Arc<isoplane_sandbox::wasm_sandbox::streams::ReplyStream>,
    pub(crate) upload: Option<Arc<isoplane_sandbox::wasm_sandbox::streams::UploadReader>>,
}

/// The single owner of an accepted request that has never entered guest
/// code. Moving it between the bounded queue and a reserved start carries
/// the same upload, completion, permit and absolute deadline.
pub(super) struct UnstartedInvocation {
    pub(super) provisional: Option<super::instances::ProvisionalStore>,
    pub(super) rec: DispatchRecord,
    pub(super) responder: super::admission::request::Responder,
    pub(super) stream: Option<Arc<isoplane_sandbox::wasm_sandbox::streams::ReplyStream>>,
    pub(super) upload: Option<Arc<isoplane_sandbox::wasm_sandbox::streams::UploadReader>>,
    pub(super) completion: Arc<InvocationOwner>,
}

impl UnstartedInvocation {
    pub(super) fn revision(&self) -> &Revision {
        self.completion.registration().revision()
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

/// A single place removed from idle, freshly restored or reserved on an
/// occupied instance. Transfer it to the start or give back its reservation.
#[must_use]
pub(super) struct InstanceLease<Phase = Reservation> {
    pub(super) slot: Arc<ResidentInstance>,
    pub(super) phase: Phase,
}

pub(super) struct Reservation {
    pub(super) activated_for_hold: bool,
    pub(super) allocation: Allocation,
}

impl InstanceLease {
    pub(super) fn reserved(
        slot: Arc<ResidentInstance>,
        allocation: Allocation,
        activated_for_hold: bool,
    ) -> Self {
        Self {
            slot,
            phase: Reservation {
                allocation,
                activated_for_hold,
            },
        }
    }
}

impl<'a> InstanceLease<&'a InvocationOwner> {
    /// Borrow the running owner only for the duration of its guarded turn.
    pub(super) fn turn(slot: &Arc<ResidentInstance>, owner: &'a InvocationOwner) -> Self {
        Self {
            slot: slot.clone(),
            phase: owner,
        }
    }
}

pub(super) enum UnstartedCause {
    Placement(PlacementError),
    Shed,
    Cancelled,
    Expired,
    HostStop,
    EntryRefused,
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
    Activation(#[source] anyhow::Error),
    #[error("instance acquisition failed")]
    Acquisition(#[source] anyhow::Error),
}

pub(super) mod artifacts;

pub(super) mod tasks;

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
pub(super) type StartBatch = VecDeque<WaitingStart>;
pub(super) struct WaitingStart {
    pub(super) queued: Instant,
    pub(super) source: Allocation,
    pub(super) job: UnstartedInvocation,
}
pub(super) enum ReturnError {
    Full,
    Closed,
}
pub(super) struct ReturnReservation(Box<dyn FnOnce(StartBatch) + Send>);
impl ReturnReservation {
    pub(super) fn new(publish: impl FnOnce(StartBatch) + Send + 'static) -> Self {
        Self(Box::new(publish))
    }
    pub(super) fn publish(self, jobs: StartBatch) {
        (self.0)(jobs)
    }
}
pub(super) type ReserveReturns =
    Box<dyn Fn(usize) -> Result<ReturnReservation, ReturnError> + Send + Sync>;

/// A wake carries no result ownership. The operation remains in its
/// generation until a matching store claims delivery or the owner closes.
pub enum ReadyWork {
    Operation {
        instance: InstanceId,
        id: isoplane_sandbox::wasm_sandbox::api::OperationId,
        ticket: Option<isoplane_sandbox::wasm_sandbox::api::OperationTicket>,
    },
    Grace {
        instance: InstanceId,
        dispatch: u64,
    },
    Background(BackgroundTurn),
}

pub struct BackgroundTurn(pub(in crate::execution_engine) InstanceId);

impl ReadyWork {
    pub fn instance(&self) -> InstanceId {
        match self {
            Self::Operation { instance, .. } | Self::Grace { instance, .. } => *instance,
            Self::Background(turn) => turn.0,
        }
    }
}

/// Host operation that failed while acquiring an instance, safe to record in telemetry.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct AcquisitionOperation(pub(super) &'static str);

/// A credit cannot be duplicated or redeemed at another instance.
pub(super) struct AllowanceDonation {
    instance: InstanceId,
    unused: Duration,
}

impl AllowanceDonation {
    pub(super) fn measured(instance: InstanceId, unused: Duration) -> Self {
        Self { instance, unused }
    }

    pub(super) fn redeem(self, instance: InstanceId) -> Option<Duration> {
        (self.instance == instance).then_some(self.unused)
    }
}
