#[cfg(any(test, feature = "test-util"))]
use crate::settings::SourceError;
use crate::settings::{SettingsCapture, ValidatedSources};
use isoplane_contracts::{capacity::InitializationLimits, config::AppManifest};
use isoplane_providers::artifact_manager::ReleaseAuthority;
use isoplane_sandbox::wasm_sandbox::{PreparationNetwork, WasmSandbox};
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

/// Operator policy for one admitted package. The caller supplies no path
/// or compiler. A pinned release excludes access to local compilation.
pub struct InstallationRequest {
    /// Admitted application identity and resource limits.
    pub policy: AppManifest,
    /// Host that verifies the runtime and restores the captured application for readback.
    pub engine: Arc<WasmSandbox>,
    /// Require this installed release. Omitting it requests the local builder and fails
    /// when local builds are disabled.
    pub release: Option<ReleaseAuthority>,
    /// Network policy and services available during application initialization.
    pub network: PreparationNetwork,
    /// Wall time, occupancy and diagnostic limits for initialization.
    pub limits: InitializationLimits,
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
