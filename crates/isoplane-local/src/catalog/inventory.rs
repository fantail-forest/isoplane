//! Startup receives the complete set or an error. Pins already acquired
//! are dropped under the same read transaction on any failure.
#[cfg(test)]
use super::DeploymentRecords;
use super::{records::installation::SelectionReader, RecordError};
use crate::{
    artifacts::{RegistrationPin, RegistrationPins},
    protected::PrivateFileError,
};
use isoplane_providers::application_metadata_source::{
    LookupError, RecordError as MetadataError, SelectedRevision,
};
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
            Self::Storage(RecordError::Protection(PrivateFileError::Unsupported)) => {
                LookupError::Denied
            }
            Self::Storage(error) => match error.read_failure() {
                MetadataError::Missing => LookupError::Unknown,
                MetadataError::Denied => LookupError::Denied,
                _ => LookupError::Unavailable,
            },
        }
    }
}

pub(super) struct SelectionInventory {
    source: SelectionReader,
    configured: Vec<String>,
    registrations: Arc<RegistrationPins>,
}

impl SelectionInventory {
    pub(super) fn new(
        source: SelectionReader,
        configured: &[&str],
        registrations: Arc<RegistrationPins>,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            registrations,
            configured: configured.iter().map(|s| s.to_string()).collect(),
        })
    }

    pub(super) async fn selected(
        self: &Arc<Self>,
    ) -> Result<Vec<SelectedRevision<Arc<RegistrationPin>>>, SelectionError> {
        let inventory = self.clone();
        tokio::task::spawn_blocking(move || inventory.load())
            .await
            .map_err(|_| LookupError::Unavailable)?
            .map_err(SelectionError::from)
    }

    fn load(&self) -> Result<Vec<SelectedRevision<Arc<RegistrationPin>>>, RecordError> {
        let read = self.source.read()?;
        self.configured
            .iter()
            .map(|app| {
                let (receipt, template, proof) = read.selected(app)?;
                let pin = self.registrations.selected(&read, receipt, proof.clone())?;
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

#[cfg(test)]
impl DeploymentRecords {
    pub(super) fn load(
        &self,
        owner: &str,
        apps: &[&str],
    ) -> Result<Vec<SelectedRevision<Arc<RegistrationPin>>>, RecordError> {
        SelectionInventory::new(self.selections(owner), apps, RegistrationPins::new(self)).load()
    }
}
