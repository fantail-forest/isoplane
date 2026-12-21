//! Source access, capture and activation are distinct capabilities.
#[cfg(unix)]
mod envelope;
#[cfg(unix)]
pub(crate) use envelope::SealTarget;
#[cfg(unix)]
pub(crate) use isoplane_contracts::lifecycle::SettingsDigest;
mod reader;

#[cfg(unix)]
use crate::artifacts::DeploymentReceipt;
use isoplane_contracts::identity::Revision;
use isoplane_contracts::lifecycle::{TemplateReference, TemplateScope};
#[cfg(unix)]
use reader::PrivateSource;
use reader::SettingsReader;
pub use reader::{validate, ApplicationSettings, SourceError};
#[cfg(unix)]
use std::path::Path;
use {
    isoplane_contracts::identity::HostGrant,
    isoplane_providers::application_secret_source::{
        ApplicationSecretSource, SettingsError, SettingsSnapshot,
    },
};

/// Held only by the installation path.
#[cfg(unix)]
pub(crate) struct SettingsCapture {
    owner: String,
    reader: SettingsReader,
}

#[cfg(unix)]
impl SettingsCapture {
    pub(crate) fn new(owner: &str, entries: Vec<ApplicationSettings>) -> Result<Self, SourceError> {
        Ok(Self {
            owner: owner.to_owned(),
            reader: SettingsReader::configured(owner.to_owned(), entries)?,
        })
    }

    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    pub(crate) fn freeze(&self, revision: &Revision) -> Result<SettingsSnapshot, SourceError> {
        let input = self.reader.source(PrivateSource {
            tenant: &self.owner,
            application: &revision.app,
        })?;
        SettingsSnapshot::freeze(
            &self.owner,
            revision.clone(),
            input.configuration,
            input.allowed_destinations,
        )
        .map_err(|_| SourceError::Owner)
    }
}

enum Binding {
    Frozen {
        settings: SettingsSnapshot,
        session_owner: Option<String>,
    },
    #[cfg(unix)]
    Sealed(std::sync::Arc<envelope::Installed>),
}

/// No serving binding can read a source file or issue a preparation snapshot.
pub(crate) struct LocalSecretStore(Binding);

impl LocalSecretStore {
    pub(crate) fn frozen(owner: &str, settings: SettingsSnapshot, scope: TemplateScope) -> Self {
        Self(Binding::Frozen {
            settings,
            session_owner: (scope == TemplateScope::Session).then(|| owner.into()),
        })
    }

    /// A reload can only revalidate the grant for the pinned publication.
    /// Both reads share an immutable binding and re-read the envelope.
    #[cfg(unix)]
    pub(crate) fn readback(
        owner: &str,
        registry: &Path,
        receipt: &DeploymentReceipt,
    ) -> Result<
        (
            impl ApplicationSecretSource,
            impl Fn() -> Result<(), SettingsError> + Send + Sync + 'static,
        ),
        SettingsError,
    > {
        let installed = std::sync::Arc::new(envelope::Installed::bind(owner, registry, receipt)?);
        let reader = Self(Binding::Sealed(installed.clone()));
        Ok((reader, move || installed.revalidate()))
    }
}

#[async_trait::async_trait]
impl ApplicationSecretSource for LocalSecretStore {
    async fn snapshot(&self, revision: &Revision) -> Result<SettingsSnapshot, SettingsError> {
        SettingsReader::read(&self.0, revision)
    }

    async fn host_grant(
        &self,
        revision: &Revision,
        receipt: &TemplateReference,
    ) -> Result<HostGrant, SettingsError> {
        SettingsReader::host_grant(&self.0, revision, receipt).await
    }
}
