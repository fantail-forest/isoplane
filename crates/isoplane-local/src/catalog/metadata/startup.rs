use super::*;
#[cfg(feature = "test-util")]
use crate::artifacts::DeploymentPin;
use crate::artifacts::{InstalledArtifacts, RegistrationIndex, RegistrationPin};
use crate::catalog::inventory::{SelectionError, SelectionInventory};
use crate::catalog::{DeploymentRecords, RecordError as StorageError, RoutePublication};
use isoplane_providers::application_metadata_source::{SelectedRevision, SelectionLookup};

/// Independent capabilities for a single host. The assembly distributes
/// them before accepting traffic. A lookup never receives the writer.
pub struct ServingCatalog {
    /// Writer for startup and live route changes.
    pub routes: RoutePublication,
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
) -> Result<ServingCatalog, StorageError> {
    let records = DeploymentRecords::open(root)?;
    let registrations = Arc::new(RegistrationIndex::default());
    Ok(ServingCatalog {
        routes: RoutePublication::installed(records.clone(), owner, limit),
        startup: LocalApplicationCatalog::startup(
            &records,
            owner,
            configured,
            registrations.clone(),
        ),
        candidates: CandidateInventory {
            records: records.clone(),
            registrations: registrations.clone(),
        },
        artifacts: InstalledArtifacts::bound(records, owner, registrations),
    })
}

impl LocalApplicationCatalog<Arc<SelectionInventory>> {
    pub(in crate::catalog) fn startup(
        records: &DeploymentRecords,
        owner: &str,
        configured: &[&str],
        registrations: Arc<RegistrationIndex>,
    ) -> SelectionLookup<Arc<RegistrationPin>, SelectionError> {
        SelectionLookup::bind(Self(SelectionInventory::new(
            records,
            owner,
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
pub struct CandidateInventory {
    records: DeploymentRecords,
    registrations: Arc<RegistrationIndex>,
}

impl CandidateInventory {
    /// Read the candidate and enter its lease in the registration index. Hold the returned
    /// pin through registration and staging.
    pub async fn candidate(
        &self,
        receipt: crate::artifacts::DeploymentReceipt,
    ) -> Result<Arc<RegistrationPin>, RecordError> {
        let records = self.records.clone();
        let pin = tokio::task::spawn_blocking(move || {
            crate::artifacts::LocalArtifactStore::candidate(&records, receipt)
        })
        .await
        .map_err(|_| RecordError::Unavailable)?
        .map_err(|error| {
            use crate::protected::PrivateFileError;
            match error {
                StorageError::Missing(_)
                | StorageError::Protection(PrivateFileError::Missing(_)) => RecordError::Missing,
                StorageError::Io { source, .. }
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    RecordError::Missing
                }
                StorageError::Identity(_)
                | StorageError::Protection(PrivateFileError::Protection(_)) => RecordError::Denied,
                StorageError::Record { .. }
                | StorageError::TooLarge(_)
                | StorageError::Protection(PrivateFileError::Changed(_)) => RecordError::Corrupt,
                _ => RecordError::Unavailable,
            }
        })?;
        self.registrations
            .offer(pin)
            .map_err(|_| RecordError::Stale)
    }

    /// A fixture already holds the publication lease. It must still use
    /// the engine's ordinary serving reader and registration path.
    #[cfg(feature = "test-util")]
    pub fn published(&self, pin: DeploymentPin) -> Result<Arc<RegistrationPin>, RecordError> {
        self.registrations
            .offer(pin)
            .map_err(|_| RecordError::Stale)
    }
}
