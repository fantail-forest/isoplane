#[cfg(any(test, feature = "test-util"))]
use crate::settings::SourceError;
use crate::settings::{SettingsCapture, ValidatedSources};
use std::sync::Arc;

/// The producer freezes only the deployment being installed, before initialization.
pub struct DeploymentInstallation {
    capture: Arc<SettingsCapture>,
}

impl DeploymentInstallation {
    /// Bind the installation to the owner and source declarations. No file
    /// is read until a producer holds the installation lock.
    pub fn configured(sources: ValidatedSources<'_>) -> Self {
        Self {
            capture: Arc::new(SettingsCapture::new(sources)),
        }
    }

    /// Supply a fixed revision to fixtures that prepare without a real installation.
    #[cfg(any(test, feature = "test-util"))]
    pub fn freeze(
        &self,
        revision: &isoplane_contracts::identity::Revision,
    ) -> Result<
        impl isoplane_providers::application_secret_source::ApplicationSecretSource,
        SourceError,
    > {
        Ok(crate::settings::LocalSecretStore::frozen(
            self.capture.owner(),
            self.capture.freeze(revision)?,
            isoplane_contracts::lifecycle::TemplateScope::Installation,
        ))
    }
}

/// Admitted content has no authority to publish or select executable bytes.
pub struct AdmittedPackage {
    /// Portable runtime input matched to this package.
    pub module: isoplane_sandbox::wasm_sandbox::ModuleInput,
    /// Runtime profile named by the package.
    pub runtime: isoplane_contracts::identity::RuntimeVersion,
    /// Validated application files mounted for initialization and execution.
    pub files: isoplane_sandbox::wasm_sandbox::GuestFiles,
}

mod failure;
pub use failure::{InputError, InstallationError, InstallationStorage, UnconfirmedWrite};
mod selection;
pub use selection::{InstallationLease, LiveHandoff, OfflineSelection, StagedRevision};
