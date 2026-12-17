use super::*;
use crate::catalog::{DeploymentPin, DeploymentRecords, RecordError as StorageError};
use isoplane_contracts::lifecycle::RegistrationSource;
use isoplane_providers::application_metadata_source::{LookupError, SelectedRevision};
use parking_lot::Mutex;

pub struct StartupInventory {
    records: DeploymentRecords,
    owner: String,
    configured: Vec<String>,
    failure: Mutex<Option<StorageError>>,
}

impl LocalApplicationCatalog<StartupInventory> {
    pub fn startup(records: &DeploymentRecords, owner: &str, configured: &[&str]) -> Self {
        Self(StartupInventory {
            records: records.clone(),
            owner: owner.into(),
            configured: configured.iter().map(|s| s.to_string()).collect(),
            failure: Mutex::default(),
        })
    }

    /// The local operator may receive the original storage error. The
    /// metadata protocol exposes only its classification.
    pub fn failure(&self) -> Option<StorageError> {
        self.0.failure.lock().take()
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource<DeploymentPin> for LocalApplicationCatalog<StartupInventory> {
    async fn selected(&self) -> Result<Vec<SelectedRevision<DeploymentPin>>, LookupError> {
        let inventory = &self.0;
        let records = inventory.records.clone();
        let owner = inventory.owner.clone();
        let configured = inventory.configured.clone();
        let pins = tokio::task::spawn_blocking(move || {
            let apps: Vec<_> = configured.iter().map(String::as_str).collect();
            records.inventory(&owner, &apps).selected()
        })
        .await
        .map_err(|_| LookupError::Unavailable)?
        .map_err(|error| {
            let reason = match error {
                StorageError::Missing(_) => LookupError::Unknown,
                StorageError::Identity(_) => LookupError::Denied,
                _ => LookupError::Unavailable,
            };
            *inventory.failure.lock() = Some(error);
            reason
        })?;
        pins.into_iter()
            .map(|pin| {
                let RegistrationSource::Selected(proof) = pin.source() else {
                    return Err(LookupError::Denied);
                };
                let template = pin
                    .receipt()
                    .template()
                    .map_err(|_| LookupError::Unavailable)?;
                inventory
                    .records
                    .verifier()
                    .check(&proof, &template)
                    .map_err(|_| LookupError::Denied)?;
                Ok(SelectedRevision {
                    revision: template.revision.clone(),
                    policy: pin.receipt().manifest.clone(),
                    runtime: template.runtime.clone(),
                    template,
                    proof,
                    backing: pin,
                })
            })
            .collect()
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
