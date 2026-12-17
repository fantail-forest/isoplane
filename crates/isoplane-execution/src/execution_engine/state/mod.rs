//! Values shared by admission, instance ownership and invocation completion.
pub(super) mod index;
pub(super) mod scope;

use super::*;

pub(super) struct Registration {
    pub(super) first: Arc<super::first_activation::FirstActivation>,
    pub(super) reuse: Mutex<Option<isoplane_contracts::identity::RegistrationId>>,
    pub(super) work: tokio::sync::watch::Sender<()>,
    pub(super) reports: accounting::ExecutionReports,
    pub(super) authority: isoplane_contracts::identity::RegistrationAuthority,
    pub(super) closed: AtomicBool,
    /// The fence closes issuance before waiting for the last right to leave.
    pub(super) pins: tokio::sync::watch::Sender<()>,
    pub(super) grant: isoplane_providers::application_secret_source::HostGrant,
    /// Instances that have had dispatches in progress, which a new dispatch
    /// may join; pruned as they are found to have none. Background work takes
    /// an instance from the idle pool and lists it here under this lock,
    /// finished work returns it under it, and a dispatch searches both under
    /// it, so a dispatch arriving meanwhile finds the instance instead of
    /// activating another.
    pub(super) shared: Mutex<Vec<Weak<ResidentInstance>>>,
    pub(super) tenant: String,
    pub(super) debug_occupancy_ms: Option<u32>,
    pub(super) manifest: AppManifest,
    pub(super) activator: Arc<dyn InstanceFactory>,
    pub(super) pool: IdleInstances,
    pub(super) meters: Arc<ApplicationUsage>,
}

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
    /// Set when the host first sees the dispatch's cancellation request: the
    /// dispatch is killed if it is still here then.
    pub(super) grace_deadline: Option<tokio::time::Instant>,
    pub(super) responder: Option<crate::execution_engine::admission::request::Responder>,
    pub(super) completion: Arc<InvocationCompletion>,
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
    pub(super) route: String,
    pub(super) rec: DispatchRecord,
    pub(super) responder: super::admission::request::Responder,
    pub(super) stream: Option<Arc<isoplane_sandbox::wasm_sandbox::streams::ReplyStream>>,
    pub(super) upload: Option<Arc<isoplane_sandbox::wasm_sandbox::streams::UploadReader>>,
    pub(super) completion: Arc<InvocationCompletion>,
}

impl UnstartedInvocation {
    pub(super) fn revision(&self) -> &Revision {
        self.completion.entry.activator.module()
    }
}

/// The producer has retained the result separately. Coalescing never
/// discards it or allocates a second place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScheduleResult {
    Queued,
    Coalesced,
    Stale,
    Stopped,
}

/// A single place removed from idle, freshly restored or reserved on an
/// occupied instance. Transfer it to the start or give back its reservation.
#[must_use]
pub(super) struct InstanceLease {
    pub(super) slot: Arc<ResidentInstance>,
    pub(super) allocation: Allocation,
}

/// The failed acquisition, retained across the final bounded join attempt.
/// Accepted owners cannot turn a placement failure back into an admission refusal.
#[derive(Debug, thiserror::Error)]
pub(super) enum PlacementError {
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
