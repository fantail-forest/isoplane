//! Read capabilities for installed applications and a single local project.
mod routes;

use isoplane_contracts::identity::{InvocationTarget, RegistrationTarget};
use isoplane_providers::application_metadata_source::{
    ApplicationMetadataSource, LookupError, RouteKey,
};
use routes::RouteTable;
pub use routes::{RouteError, RoutePublication};
use std::sync::Arc;

/// The project listener owns its entire address. A shared server requires an exact host.
pub struct PublishedRoutes {
    binding: Scope,
}
enum Scope {
    Project(ProjectRoute),
    Installed(Arc<RouteTable>),
}

/// Optional project turn, kept until both execution and the transport
/// have released their exact target. Only a debugger needs exclusion.
type Acquire = dyn Fn() -> Result<Arc<dyn Send + Sync>, LookupError> + Send + Sync;
struct ProjectRoute {
    target: Arc<RegistrationTarget>,
    generation: u64,
    acquire: Option<Box<Acquire>>,
}

impl ProjectRoute {
    fn resolve(&self) -> Result<InvocationTarget, LookupError> {
        let backing: Arc<dyn Send + Sync> = match &self.acquire {
            Some(acquire) => acquire()?,
            None => self.target.clone(),
        };
        self.target.pin(backing).ok_or(LookupError::Unavailable)
    }
}

/// The read side of a published route set. It carries no control handle.
pub struct LocalApplicationCatalog<Access = PublishedRoutes>(Access);

impl LocalApplicationCatalog {
    fn installed(routes: Arc<RouteTable>) -> Self {
        Self(PublishedRoutes {
            binding: Scope::Installed(routes),
        })
    }

    /// Bind a development listener to the current project revision.
    pub fn project(target: RegistrationTarget) -> Self {
        Self::project_generation(target, 1, None)
    }

    pub fn project_generation(
        target: RegistrationTarget,
        generation: u64,
        acquire: Option<Box<Acquire>>,
    ) -> Self {
        Self(PublishedRoutes {
            binding: Scope::Project(ProjectRoute {
                target: Arc::new(target),
                generation,
                acquire,
            }),
        })
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource for LocalApplicationCatalog {
    async fn resolve(&self, key: &RouteKey) -> Result<InvocationTarget, LookupError> {
        match &self.0.binding {
            Scope::Project(route) => route.resolve(),
            Scope::Installed(routes) => routes.lookup(key).ok_or(LookupError::Unknown),
        }
    }

    fn generation(&self) -> u64 {
        match &self.0.binding {
            Scope::Project(route) => route.generation,
            Scope::Installed(routes) => routes.generation(),
        }
    }
}

mod installation;
pub use installation::{AdmittedPackage, DeploymentInstallation};

mod records;

/// Access to the selected applications of a protected local installation.
#[cfg(unix)]
pub type DeploymentRecords = records::DeploymentRecords<records::installation::Installation>;
#[cfg(unix)]
pub(crate) use records::installation::io as record_io;
#[cfg(unix)]
pub use records::installation::{
    new_publication, DaemonLease, DeploymentLock, DeploymentPin, RecordError, SelectionInventory,
    MAX_SELECTION_BYTES,
};

#[cfg(unix)]
pub use routes::publication::{
    PublicationError, PublicationIntent, PublicationLimit, RouteStatus, StartupGuard,
};

mod metadata;
pub(crate) use metadata::RevisionMetadata;
#[cfg(unix)]
pub use metadata::{CandidateInventory, StartupInventory};

pub mod archive;

#[cfg(unix)]
pub use installation::{
    InstallationError, InstallationLease, InstallationRequest, OfflineSelection, StagedRevision,
};
