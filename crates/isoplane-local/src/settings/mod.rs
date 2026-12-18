//! Source access, capture and activation are distinct capabilities.
mod envelope;
#[cfg(unix)]
pub(crate) use envelope::SealTarget;
#[cfg(unix)]
pub(crate) use isoplane_contracts::lifecycle::SettingsDigest;
mod reader;

use crate::artifacts::DeploymentReceipt;
use isoplane_contracts::identity::Revision;
use isoplane_contracts::lifecycle::{TemplateReference, TemplateScope};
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
        Ok(LocalSecretStore::frozen(
            &self.owner,
            frozen,
            TemplateScope::Installation,
        ))
    }
}

enum Binding {
    Frozen {
        settings: SettingsSnapshot,
        session_owner: Option<String>,
    },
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
        let installed = Self::sealed(owner, registry, receipt)?;
        let reader = Self(Binding::Sealed(installed.clone()));
        let binding = Binding::Sealed(installed);
        let reference = receipt.template().map_err(|_| SettingsError::Malformed)?;
        let epoch = receipt.condition().settings;
        let owner = owner.to_owned();
        let recheck = move || {
            let grant = SettingsReader::host_grant(&binding, &reference.revision, &reference)?;
            grant.verify(&owner, &reference)?;
            if grant.epoch() != epoch {
                return Err(SettingsError::WrongEpoch);
            }
            Ok(())
        };
        Ok((reader, recheck))
    }

    fn sealed(
        owner: &str,
        registry: &Path,
        receipt: &DeploymentReceipt,
    ) -> Result<std::sync::Arc<envelope::Installed>, SettingsError> {
        Ok(std::sync::Arc::new(envelope::Installed::bind(
            owner, registry, receipt,
        )?))
    }
}

/// Bind one read-only grant source to the exact installed receipt.
pub fn installed(
    owner: &str,
    registry: &Path,
    receipt: &DeploymentReceipt,
) -> Result<impl ApplicationSecretSource, SettingsError> {
    Ok(LocalSecretStore(Binding::Sealed(LocalSecretStore::sealed(
        owner, registry, receipt,
    )?)))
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
        if let Binding::Sealed(binding) = &self.0 {
            let reference = receipt.clone();
            let requested = revision.clone();
            let sealed = Binding::Sealed(binding.clone());
            return tokio::task::spawn_blocking(move || {
                SettingsReader::host_grant(&sealed, &requested, &reference)
            })
            .await
            .map_err(|_| SettingsError::Unavailable)?;
        }
        SettingsReader::host_grant(&self.0, revision, receipt)
    }
}
