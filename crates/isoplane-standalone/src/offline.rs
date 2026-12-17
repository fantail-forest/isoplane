//! Compose a release publisher without mounting a settings provider,
//! reading an application archive or opening the deployment catalog.
use crate::configuration::ServerConfiguration;
use anyhow::Context;
use isoplane_contracts::identity::BaselineId;
use isoplane_local::{artifacts::LocalArtifactStore, protected};
use isoplane_runtime_build::{
    compilation_cache::CompilationCache, runtime_publication::RuntimePublication,
    runtime_validation::BuildProfile,
};
use isoplane_sandbox::wasm_sandbox::{image::runtime::BaselineRequest, WasmSandbox};
use std::{path::Path, sync::Arc};
use zeroize::Zeroizing;

/// Publish the approved release for an application's runtime profile.
/// The caller supplies an owner-only PKCS#8 file for this invocation.
pub async fn publish_runtime(
    config: &Path,
    app: &str,
    signing_key: &Path,
) -> anyhow::Result<BaselineId> {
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
    let engine = Arc::new(WasmSandbox::new(verified.profile())?);
    let (authority, source) = release.approve(&inventory, &policy.manifest, &engine)?;
    let profile = BuildProfile {
        engine,
        module: source.policy.clone(),
    };
    let producer = {
        let key = Zeroizing::new(protected::read(signing_key, 4097)?);
        RuntimePublication::authorize(authority.clone(), profile, &key)?
    };
    // SAFETY: the operator selects this private installation and its signing
    // pin independently of any package. Only the offline writer can
    // install immutable releases. Its code cache receives compiler output.
    let destination = unsafe { LocalArtifactStore::offline(&settings.data_dir, authority)? };
    let cache = unsafe {
        CompilationCache::from_trusted_directory(settings.data_dir.join("runtime-compiler"))?
    };
    Ok(producer
        .publish(BaselineRequest { source, limits }, &cache, &destination)
        .await?)
}
