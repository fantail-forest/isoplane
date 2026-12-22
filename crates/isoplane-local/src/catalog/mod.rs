//! Read capabilities for installed applications and a single local project.
#[cfg(any(unix, test, feature = "test-util"))]
mod routes;

use isoplane_contracts::identity::{InvocationTarget, RegistrationTarget};
use isoplane_providers::application_metadata_source::{
    ApplicationMetadataSource, LookupError, RouteKey, RouteLookup,
};
#[cfg(any(unix, test, feature = "test-util"))]
use routes::RouteTable;
#[cfg(any(unix, test, feature = "test-util"))]
pub use routes::{LiveRoutes, RouteError, RoutePublication};
use std::sync::Arc;

/// The project listener owns its entire address. A shared server requires an exact host.
struct PublishedRoutes {
    binding: Scope,
    observe: Box<dyn Fn(u64) + Send + Sync>,
}
enum Scope {
    Project(ProjectRoute),
    #[cfg(any(unix, test, feature = "test-util"))]
    Installed(Arc<RouteTable>),
}

/// Optional project turn, kept until both execution and the transport
/// have released their exact target. Only a debugger needs exclusion.
type Acquire = dyn Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync;
struct ProjectRoute {
    target: Arc<RegistrationTarget>,
    generation: u64,
    acquire: Option<Box<Acquire>>,
}

impl ProjectRoute {
    fn resolve(&self) -> Result<InvocationTarget, LookupError> {
        let backing: Arc<dyn Send + Sync> = match &self.acquire {
            Some(acquire) => acquire().ok_or(LookupError::Unavailable)?,
            None => self.target.clone(),
        };
        self.target.pin(backing).ok_or(LookupError::Unavailable)
    }
}

/// The read side of a published route set. It carries no control handle.
struct LocalApplicationCatalog<Access = PublishedRoutes>(Access);

impl LocalApplicationCatalog {
    #[cfg(any(unix, test, feature = "test-util"))]
    fn installed(routes: Arc<RouteTable>, observe: impl Fn(u64) + Send + Sync + 'static) -> Self {
        Self(PublishedRoutes {
            binding: Scope::Installed(routes),
            observe: Box::new(observe),
        })
    }
}

/// Bind one loopback listener to this generation. The optional turn
/// protects a debugger until both delivery and execution finish.
pub fn project(
    target: RegistrationTarget,
    generation: u64,
    acquire: Option<Box<Acquire>>,
    observe: impl Fn(u64) + Send + Sync + 'static,
) -> RouteLookup {
    RouteLookup::bind(LocalApplicationCatalog(PublishedRoutes {
        observe: Box::new(observe),
        binding: Scope::Project(ProjectRoute {
            target: Arc::new(target),
            generation,
            acquire,
        }),
    }))
}

#[async_trait::async_trait]
impl ApplicationMetadataSource for LocalApplicationCatalog {
    async fn resolve(&self, _key: &RouteKey) -> Result<InvocationTarget, LookupError> {
        // Capture the generation and pin together. Report only after
        // releasing the table lock, even on a miss.
        let (generation, result) = match &self.0.binding {
            Scope::Project(route) => (route.generation, route.resolve()),
            #[cfg(any(unix, test, feature = "test-util"))]
            Scope::Installed(routes) => routes.resolve(_key),
        };
        (self.0.observe)(generation);
        result
    }
}

#[cfg(unix)]
mod installation;
#[cfg(unix)]
pub use installation::{AdmittedPackage, DeploymentInstallation};

#[cfg(unix)]
mod inventory;
#[cfg(unix)]
pub use inventory::SelectionError;
#[cfg(any(unix, feature = "development"))]
mod records;

/// Access to the selected applications of a protected local installation.
#[cfg(unix)]
pub(crate) type DeploymentRecords = records::DeploymentRecords<records::installation::Installation>;
#[cfg(unix)]
pub(crate) use records::installation::{
    io as record_io, DeploymentLock, DurableReferences, PublisherProof, SelectionRead, StagedRecord,
};
#[cfg(unix)]
pub use records::installation::{DaemonLease, OperatorEndpoint, RecordError, MAX_SELECTION_BYTES};

#[cfg(unix)]
pub use routes::publication::{PublicationError, PublicationIntent, PublicationLimit, RouteStatus};
#[cfg(unix)]
pub use routes::{HostRoutes, StartupGuard, StartupRoutes};

#[cfg(any(unix, feature = "development"))]
mod metadata;
#[cfg(feature = "development")]
pub(crate) use metadata::session_revision;
#[cfg(unix)]
pub(crate) use metadata::{installed_revision, staged_revision};
#[cfg(unix)]
pub use metadata::{serving, CandidateInventory, ServingCatalog};

/// Decode a bounded portable package and validate its layout before installation.
pub mod archive;

#[cfg(unix)]
pub use installation::{
    InputError, InstallationError, InstallationLease, InstallationRequest, InstallationStorage,
    LiveHandoff, OfflineSelection, StagedRevision, UnconfirmedWrite,
};

#[cfg(all(unix, feature = "test-util"))]
pub mod testing {
    pub use crate::protected::write_new;
    pub type DeploymentPin = crate::artifacts::DeploymentPin;
    pub type DeploymentRecords = super::DeploymentRecords;

    pub fn collect(lock: &super::DeploymentLock) -> crate::artifacts::CollectionReport {
        crate::artifacts::LocalArtifactStore::collect(lock)
    }
}
