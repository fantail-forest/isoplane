use super::*;
#[cfg(feature = "test-util")]
use crate::artifacts::DeploymentPin;
use crate::artifacts::{InstalledArtifacts, RegistrationPin, RegistrationPins};
use crate::catalog::inventory::{SelectionError, SelectionInventory};
use crate::catalog::{DeploymentRecords, RecordError as StorageError, RoutePublication};
use isoplane_providers::application_metadata_source::{
    RouteLookup, SelectedRevision, SelectionLookup,
};

/// Independent capabilities for a single host. The assembly distributes
/// them before accepting traffic. A lookup never receives the writer.
pub struct ServingCatalog {
    /// Ingress can pin live targets without acquiring publication authority.
    pub lookup: RouteLookup,
    /// The host retains startup and shutdown and delegates the two control roles.
    pub routes: RoutePublication<crate::catalog::HostRoutes>,
    /// One inventory of the configured applications in startup order.
    pub startup: SelectionLookup<Arc<RegistrationPin>, SelectionError>,
    /// Verify and pin a staged receipt for a live command.
    pub candidates: CandidateInventory,
    /// Serving reader bound to the same installation and registration index.
    pub artifacts: InstalledArtifacts,
}

/// Bind the installation once. Serving code never receives its records
/// handle, staging authority or underlying directory.
pub fn serving(
    root: &std::path::Path,
    owner: &str,
    limit: usize,
    configured: &[&str],
    observe: impl Fn(u64) + Send + Sync + 'static,
) -> Result<ServingCatalog, StorageError> {
    let records = DeploymentRecords::open(root)?;
    let (artifacts, registrations) = InstalledArtifacts::bound(records.clone(), owner);
    let (routes, table) = RoutePublication::installed(records.clone(), owner, limit);
    Ok(ServingCatalog {
        lookup: RouteLookup::bind(LocalApplicationCatalog::installed(table, observe)),
        routes,
        startup: LocalApplicationCatalog::startup(
            &records,
            owner,
            configured,
            registrations.clone(),
        ),
        candidates: CandidateInventory(registrations),
        artifacts,
    })
}

impl LocalApplicationCatalog<Arc<SelectionInventory>> {
    pub(in crate::catalog) fn startup(
        records: &DeploymentRecords,
        owner: &str,
        configured: &[&str],
        registrations: Arc<RegistrationPins>,
    ) -> SelectionLookup<Arc<RegistrationPin>, SelectionError> {
        SelectionLookup::bind(Self(SelectionInventory::new(
            records.selections(owner),
            configured,
            registrations,
        )))
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource<Arc<RegistrationPin>, SelectionError>
    for LocalApplicationCatalog<Arc<SelectionInventory>>
{
    async fn selected(
        &self,
    ) -> Result<Vec<SelectedRevision<Arc<RegistrationPin>>>, SelectionError> {
        self.0.selected().await
    }
}

/// A live command can bind the receipt presented by the operator. It
/// cannot enumerate deployments or replace an active registration.
#[cfg_attr(feature = "test-util", derive(Clone))]
pub struct CandidateInventory(Arc<RegistrationPins>);

impl CandidateInventory {
    /// Read the candidate and enter its lease in the registration index. Hold the returned
    /// pin through registration and staging.
    pub async fn candidate(
        &self,
        receipt: crate::artifacts::DeploymentReceipt,
    ) -> Result<Arc<RegistrationPin>, RecordError> {
        let pins = self.0.clone();
        tokio::task::spawn_blocking(move || pins.candidate(receipt))
            .await
            .map_err(|_| RecordError::Unavailable)?
    }

    /// A fixture already holds the publication lease. It must still use
    /// the engine's ordinary serving reader and registration path.
    #[cfg(feature = "test-util")]
    pub fn published(&self, pin: DeploymentPin) -> Result<Arc<RegistrationPin>, RecordError> {
        self.0.published(pin)
    }
}
