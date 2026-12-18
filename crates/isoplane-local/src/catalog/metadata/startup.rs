use super::*;
use crate::catalog::inventory::{SelectionError, SelectionInventory};
use crate::catalog::{DeploymentPin, DeploymentRecords, RecordError as StorageError};
use isoplane_providers::application_metadata_source::{LookupError, SelectedRevision};

use crate::artifacts::{InstalledArtifacts, RegistrationIndex, RegistrationPin};
use crate::catalog::RoutePublication;

/// Independent capabilities for a single host. The assembly distributes
/// them before accepting traffic. A lookup never receives the writer.
pub struct ServingCatalog {
    /// Writer for startup and live route changes.
    pub routes: RoutePublication,
    /// One inventory of the configured applications in startup order.
    pub startup: StartupInventory,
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
        startup: StartupInventory {
            catalog: LocalApplicationCatalog::startup(&records, owner, configured),
            registrations: registrations.clone(),
        },
        candidates: CandidateInventory {
            catalog: LocalApplicationCatalog(records.clone()),
            registrations: registrations.clone(),
        },
        artifacts: InstalledArtifacts::bound(records, owner, registrations),
    })
}

/// Only startup reads the configured set. Bind all pins before the first
/// registration. A failed read or bind releases the entire provisional set.
pub struct StartupInventory {
    catalog: LocalApplicationCatalog<Selections>,
    registrations: Arc<RegistrationIndex>,
}

impl StartupInventory {
    /// Consume the startup authority and offer the entire set to the
    /// registration reader. A failed offer releases all provisional pins.
    pub async fn selected(
        self,
    ) -> Result<Vec<SelectedRevision<Arc<RegistrationPin>>>, SelectionError> {
        let selected = self.catalog.selected().await?;
        selected
            .into_iter()
            .map(|item| {
                Ok(SelectedRevision {
                    revision: item.revision,
                    policy: item.policy,
                    runtime: item.runtime,
                    template: item.template,
                    proof: item.proof,
                    backing: self
                        .registrations
                        .offer(item.backing)
                        .map_err(|_| LookupError::Denied)?,
                })
            })
            .collect()
    }
}

/// Read-only access to the configured startup set for a single owner.
pub(in crate::catalog) struct Selections {
    inventory: Arc<SelectionInventory>,
}

impl LocalApplicationCatalog<Selections> {
    /// Bind deployment order and owner before any selection is read.
    pub(in crate::catalog) fn startup(
        records: &DeploymentRecords,
        owner: &str,
        configured: &[&str],
    ) -> Self {
        Self(Selections {
            inventory: SelectionInventory::new(records, owner, configured),
        })
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource<DeploymentPin, SelectionError>
    for LocalApplicationCatalog<Selections>
{
    async fn selected(&self) -> Result<Vec<SelectedRevision<DeploymentPin>>, SelectionError> {
        self.0.inventory.selected().await
    }
}

/// A live command can bind the receipt presented by the operator. It
/// cannot enumerate deployments or replace an active registration.
pub struct CandidateInventory {
    catalog: LocalApplicationCatalog<DeploymentRecords>,
    registrations: Arc<RegistrationIndex>,
}

impl CandidateInventory {
    /// Read the candidate and enter its lease in the registration index. Hold the returned
    /// pin through registration and staging.
    pub async fn candidate(
        &self,
        receipt: crate::artifacts::DeploymentReceipt,
    ) -> Result<Arc<RegistrationPin>, RecordError> {
        let pin = self.catalog.candidate(receipt).await?;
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

impl LocalApplicationCatalog<DeploymentRecords> {
    /// Pin the opaque locator before readback. Only the verified artifact
    /// and grant can authorize a later registration.
    async fn candidate(
        &self,
        receipt: crate::artifacts::DeploymentReceipt,
    ) -> Result<DeploymentPin, RecordError> {
        let records = self.0.clone();
        tokio::task::spawn_blocking(move || {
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
        })
    }
}
