//! Values shared by admission, instance ownership and invocation completion.
use super::*;

pub(super) struct ModuleEntry {
    pub(super) registration: isoplane_contracts::identity::RegistrationId,
    pub(super) configuration:
        Arc<parking_lot::RwLock<isoplane_providers::application_secret_source::GuestSettings>>,
    pub(super) instances: Arc<crate::admission::ApplicationInstances>,
    /// Instances that have had dispatches in progress, which a new dispatch
    /// may join; pruned as they are found to have none. Background work takes
    /// an instance from the idle pool and lists it here under this lock,
    /// finished work returns it under it, and a dispatch searches both under
    /// it, so a dispatch arriving meanwhile finds the instance instead of
    /// activating another.
    pub(super) shared: Mutex<Vec<Weak<Slot>>>,
    pub(super) tenant: String,
    pub(super) debug_occupancy_ms: Option<u32>,
    pub(super) manifest: AppManifest,
    pub(super) activator: Arc<dyn Activator>,
    pub(super) pool: InstancePool,
    pub(super) meters: Arc<Meters>,
    pub(super) endpoint_exceptions: Arc<[std::net::SocketAddr]>,
}

/// The cell's bookkeeping for one resident instance.
pub(super) struct Resident {
    pub(super) slot: Arc<Slot>,
    pub(super) module: Revision,
    pub(super) registration: Arc<ModuleEntry>,
}

pub(super) struct ActiveDispatch {
    pub(super) dispatch_id: u64,
    pub(super) module: Revision,
    pub(super) route: String,
    /// Set when the host first sees the dispatch's cancellation request: the
    /// dispatch is killed if it is still here then.
    pub(super) grace_deadline: Option<tokio::time::Instant>,
    pub(super) responder: Option<super::dispatch_api::Responder>,
    pub(super) completion: Arc<DispatchCompletion>,
}
