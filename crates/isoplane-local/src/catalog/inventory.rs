//! Startup receives the complete set or an error. Pins already acquired
//! are dropped under the same read transaction on any failure.
use super::{DeploymentPin, DeploymentRecords, RecordError};
use crate::{artifacts::LocalArtifactStore, protected::PrivateFileError};
use isoplane_contracts::lifecycle::RegistrationSource;
use isoplane_providers::application_metadata_source::{LookupError, SelectedRevision};
use std::sync::Arc;

/// A failed inventory read carries its own installation diagnostic.
#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    /// The inventory could not resolve the requested set of applications.
    #[error(transparent)]
    Lookup(#[from] LookupError),
    /// A failure reading the selection or acquiring its artifact pin.
    #[error(transparent)]
    Storage(#[from] RecordError),
}

impl SelectionError {
    /// Classify a failed read for the control channel while retaining
    /// the installation diagnostic for the operator.
    pub fn reason(&self) -> LookupError {
        match self {
            Self::Lookup(reason) => *reason,
            Self::Storage(error) => match error {
                RecordError::Missing(_) | RecordError::Protection(PrivateFileError::Missing(_)) => {
                    LookupError::Unknown
                }
                RecordError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
                    LookupError::Unknown
                }
                RecordError::Identity(_)
                | RecordError::Protection(
                    PrivateFileError::Protection(_) | PrivateFileError::Unsupported,
                ) => LookupError::Denied,
                _ => LookupError::Unavailable,
            },
        }
    }
}

pub(super) struct SelectionInventory {
    records: DeploymentRecords,
    owner: String,
    configured: Vec<String>,
}

impl SelectionInventory {
    pub(super) fn new(records: &DeploymentRecords, owner: &str, configured: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            records: records.clone(),
            owner: owner.into(),
            configured: configured.iter().map(|s| s.to_string()).collect(),
        })
    }

    pub(super) async fn selected(
        self: &Arc<Self>,
    ) -> Result<Vec<SelectedRevision<DeploymentPin>>, SelectionError> {
        let inventory = self.clone();
        tokio::task::spawn_blocking(move || inventory.load())
            .await
            .map_err(|_| LookupError::Unavailable)?
            .map_err(SelectionError::from)
    }

    pub(in crate::catalog) fn load(
        &self,
    ) -> Result<Vec<SelectedRevision<DeploymentPin>>, RecordError> {
        let read = self.records.read_selections(&self.owner)?;
        self.configured
            .iter()
            .map(|app| {
                let (receipt, proof) = read.selected(app)?;
                let template = receipt
                    .template()
                    .map_err(|_| RecordError::Identity(app.clone()))?;
                self.records
                    .verifier()
                    .check(&proof, &template)
                    .map_err(|_| RecordError::Identity(app.clone()))?;
                let pin = LocalArtifactStore::pin(
                    read.transaction(),
                    receipt,
                    RegistrationSource::Selected(proof.clone()),
                )?;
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
