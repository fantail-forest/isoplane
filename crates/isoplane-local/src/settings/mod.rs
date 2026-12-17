//! Source access, capture and activation are distinct capabilities.
mod envelope;
mod reader;

use crate::artifacts::DeploymentReceipt;
use isoplane_contracts::identity::Revision;
use isoplane_contracts::lifecycle::TemplateReference;
pub use reader::{validate, ApplicationSettings, SourceError};
use reader::{PrivateSource, SettingsReader};
use std::path::Path;
use {
    isoplane_contracts::identity::HostGrant,
    isoplane_providers::application_secret_source::{
        ApplicationSecretSource, SettingsError, SettingsSnapshot,
    },
};

/// Held only by the installation path.
pub(crate) struct SettingsCapture {
    owner: String,
    reader: SettingsReader,
}

impl SettingsCapture {
    pub(crate) fn new(owner: &str, entries: Vec<ApplicationSettings>) -> Result<Self, SourceError> {
        Ok(Self {
            owner: owner.to_owned(),
            reader: SettingsReader::configured(owner.to_owned(), entries)?,
        })
    }

    pub(crate) fn freeze(&self, revision: &Revision) -> Result<LocalSecretStore, SourceError> {
        let input = self.reader.source(PrivateSource {
            tenant: &self.owner,
            application: &revision.app,
        })?;
        let frozen = SettingsSnapshot::freeze(
            &self.owner,
            revision.clone(),
            input.configuration,
            input.allowed_destinations,
        )
        .map_err(|_| SourceError::Owner)?;
        Ok(LocalSecretStore(Binding::Frozen(frozen)))
    }
}

enum Binding {
    Frozen(SettingsSnapshot),
    Sealed(Box<envelope::Installed>),
}

/// No serving binding can read a source file or issue a preparation snapshot.
pub struct LocalSecretStore(Binding);

impl LocalSecretStore {
    pub fn installed(
        owner: &str,
        registry: &Path,
        receipt: &DeploymentReceipt,
    ) -> Result<impl ApplicationSecretSource, SettingsError> {
        Ok(Self(Binding::Sealed(Box::new(envelope::Installed::bind(
            owner, registry, receipt,
        )?))))
    }
}

#[async_trait::async_trait]
impl ApplicationSecretSource for LocalSecretStore {
    async fn snapshot(&self, revision: &Revision) -> Result<SettingsSnapshot, SettingsError> {
        match &self.0 {
            Binding::Frozen(settings) if settings.revision().app != revision.app => {
                Err(SettingsError::Denied)
            }
            Binding::Frozen(settings) if settings.revision() != revision => {
                Err(SettingsError::WrongEpoch)
            }
            Binding::Frozen(settings) => Ok(settings.clone()),
            Binding::Sealed(_) => Err(SettingsError::Denied),
        }
    }

    async fn host_grant(
        &self,
        revision: &Revision,
        receipt: &TemplateReference,
    ) -> Result<HostGrant, SettingsError> {
        match &self.0 {
            Binding::Sealed(binding) => SettingsReader::host_grant(binding, revision, receipt),
            Binding::Frozen(_) => Err(SettingsError::Denied),
        }
    }
}
