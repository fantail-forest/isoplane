//! The offline tool shares the serving host's validated inventory and
//! target profile. No private key or installation writer enters this module.
use super::ServerConfiguration;
use anyhow::Context;
use isoplane_providers::artifact_manager::ReleaseAuthority;
use isoplane_sandbox::wasm_sandbox::{BaselineRequest, WasmSandbox};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// Operator-selected inputs for one offline build. Application files and
/// deployment settings are excluded from the shared runtime.
#[non_exhaustive]
pub struct ApprovedRelease {
    /// Installation selected by the server configuration.
    pub data_dir: PathBuf,
    /// Name, signing pin and required release profile.
    pub authority: ReleaseAuthority,
    /// Sandbox configured for the same target as the serving host.
    pub engine: Arc<WasmSandbox>,
    /// Verified runtime bytes and the initialization limits for this build.
    pub request: BaselineRequest,
}

impl ApprovedRelease {
    /// Resolve the pinned release for one configured application.
    pub fn load(config: &Path, app: &str) -> anyhow::Result<Self> {
        let verified = ServerConfiguration::validate(ServerConfiguration::load(config)?)?;
        let settings = verified.inputs();
        let policy = settings
            .apps
            .iter()
            .find(|policy| policy.manifest.name == app)
            .context("the requested application is not configured")?;
        let release = policy
            .runtime_release
            .as_ref()
            .context("offline publication requires apps.runtime_release")?;
        let limits = settings
            .preparation
            .as_ref()
            .context("missing preparation configuration")?
            .limits();
        let inventory =
            ServerConfiguration::inventory(&verified)?.context("missing runtime inventory")?;
        let engine = Arc::new(WasmSandbox::new(verified.profile().clone())?);
        let (authority, source) = release.approve(&inventory, &policy.manifest, &engine)?;
        Ok(Self {
            data_dir: settings.data_dir.clone(),
            authority,
            engine,
            request: BaselineRequest { source, limits },
        })
    }
}
