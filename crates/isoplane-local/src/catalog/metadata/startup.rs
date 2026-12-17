use super::*;
use crate::catalog::inventory::SelectionInventory;
use crate::catalog::{DeploymentPin, DeploymentRecords, RecordError as StorageError};
use isoplane_providers::application_metadata_source::{LookupError, SelectedRevision};

/// Read-only access to the configured startup set for a single owner.
pub struct StartupInventory {
    inventory: Arc<SelectionInventory>,
}

impl LocalApplicationCatalog<StartupInventory> {
    /// Bind deployment order and owner before any selection is read.
    pub fn startup(records: &DeploymentRecords, owner: &str, configured: &[&str]) -> Self {
        Self(StartupInventory {
            inventory: SelectionInventory::new(records, owner, configured),
        })
    }

    /// Return the original local storage failure for operator diagnostics.
    pub fn failure(&self) -> Option<StorageError> {
        self.0.inventory.failure()
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource<DeploymentPin> for LocalApplicationCatalog<StartupInventory> {
    async fn selected(&self) -> Result<Vec<SelectedRevision<DeploymentPin>>, LookupError> {
        self.0.inventory.selected().await
    }
}

/// Live admission may pin a supplied receipt but cannot enumerate,
/// select, retire or collect any installed applications.
pub struct CandidateInventory {
    records: DeploymentRecords,
}

impl LocalApplicationCatalog<CandidateInventory> {
    /// Restrict the records handle to the live admission role.
    pub fn candidates(records: &DeploymentRecords) -> Self {
        Self(CandidateInventory {
            records: records.clone(),
        })
    }

    /// Pin the opaque locator before readback. Only the verified artifact
    /// and grant can authorize a later registration.
    pub async fn candidate(
        &self,
        receipt: crate::artifacts::DeploymentReceipt,
    ) -> Result<DeploymentPin, RecordError> {
        let records = self.0.records.clone();
        tokio::task::spawn_blocking(move || records.candidate(receipt))
            .await
            .map_err(|_| RecordError::Unavailable)?
            .map_err(|error| {
                use crate::protected::PrivateFileError;
                match error {
                    StorageError::Missing(_)
                    | StorageError::Protection(PrivateFileError::Missing(_)) => {
                        RecordError::Missing
                    }
                    StorageError::Io { source, .. }
                        if source.kind() == std::io::ErrorKind::NotFound =>
                    {
                        RecordError::Missing
                    }
                    StorageError::Identity(_)
                    | StorageError::Protection(PrivateFileError::Protection(_)) => {
                        RecordError::Denied
                    }
                    StorageError::Record { .. }
                    | StorageError::TooLarge(_)
                    | StorageError::Protection(PrivateFileError::Changed(_)) => {
                        RecordError::Corrupt
                    }
                    _ => RecordError::Unavailable,
                }
            })
    }
}
