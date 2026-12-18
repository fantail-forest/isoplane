use crate::settings::{ApplicationSettings, SettingsCapture, SourceError};
use isoplane_contracts::identity::Revision;
use isoplane_providers::application_secret_source::ApplicationSecretSource;

/// The producer freezes only the deployment being installed, before initialization.
pub struct DeploymentInstallation {
    capture: std::sync::Arc<SettingsCapture>,
    #[cfg(unix)]
    authority: std::sync::Arc<()>,
    #[cfg(unix)]
    owner: String,
}
impl DeploymentInstallation {
    /// Bind a producer to the owner and validated application settings. A later stage
    /// freezes values for one revision.
    pub fn configured(owner: &str, entries: Vec<ApplicationSettings>) -> Result<Self, SourceError> {
        Ok(Self {
            #[cfg(unix)]
            authority: std::sync::Arc::new(()),
            #[cfg(unix)]
            owner: owner.to_owned(),
            capture: std::sync::Arc::new(SettingsCapture::new(owner, entries)?),
        })
    }

    /// Every new deployment gets an independent, revision-scoped reader.
    pub fn freeze(&self, revision: &Revision) -> Result<impl ApplicationSecretSource, SourceError> {
        self.capture.freeze(revision)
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

#[cfg(unix)]
mod failure;
#[cfg(unix)]
pub use failure::{InputError, InstallationError, InstallationStorage, UnconfirmedWrite};
#[cfg(unix)]
mod selection;
#[cfg(unix)]
pub use selection::{InstallationLease, OfflineSelection, StagedRevision};
