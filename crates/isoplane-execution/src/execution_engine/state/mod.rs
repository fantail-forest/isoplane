//! Values shared by admission, instance ownership and invocation completion.
pub(super) mod index;
pub(super) mod scope;

use super::*;

pub(super) struct Registration {
    pub(super) registration: isoplane_contracts::identity::RegistrationId,
    pub(super) configuration:
        Arc<parking_lot::RwLock<isoplane_providers::application_secret_source::GuestSettings>>,
    pub(super) instances:
        Arc<crate::execution_engine::instances::reservations::ApplicationInstances>,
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
    pub(super) meters: Arc<ExecutionAccounting>,
    pub(super) endpoint_exceptions: Arc<[std::net::SocketAddr]>,
}

/// The executor's bookkeeping for one resident instance.
pub(super) struct Resident {
    pub(super) slot: Arc<ResidentInstance>,
    pub(super) module: Revision,
    pub(super) registration: Arc<Registration>,
}

pub(super) struct InFlight {
    pub(super) dispatch_id: u64,
    pub(super) module: Revision,
    pub(super) route: String,
    /// Set when the host first sees the dispatch's cancellation request: the
    /// dispatch is killed if it is still here then.
    pub(super) grace_deadline: Option<tokio::time::Instant>,
    pub(super) responder: Option<crate::execution_engine::admission::request::Responder>,
    pub(super) completion: Arc<InvocationCompletion>,
}
