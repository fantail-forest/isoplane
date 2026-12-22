//! The offline command composes the trusted runtime builder with a local
//! release writer. Neither service startup nor deployment runs this path.
#![deny(unsafe_op_in_unsafe_fn)]

use crate::{configuration::ServerConfiguration, runtime_assembly::installed_release};
use anyhow::Context;
use clap::Parser;
use isoplane_contracts::identity::BaselineId;
use isoplane_local::{artifacts, read_private_file};
use isoplane_runtime_build::{
    baseline::NativeStorage, runtime_publication::RuntimePublication,
    runtime_validation::BuildProfile,
};
use isoplane_sandbox::wasm_sandbox::{BaselineRequest, WasmSandbox};
use std::{path::PathBuf, sync::Arc};
use zeroize::Zeroizing;

/// Build and install the runtime release pinned by one application policy.
#[derive(Parser)]
struct Command {
    /// Operator configuration with the SDK inventory and public key.
    #[arg(long)]
    config: PathBuf,
    /// Application whose runtime and memory policy select the release.
    #[arg(long)]
    app: String,
    /// Owner-only binary Ed25519 PKCS#8 file for this invocation.
    #[arg(long)]
    signing_key: PathBuf,
}

/// Run the offline release command. Only this command reads the operator's
/// signing key and opens an installation for publishing a trusted runtime.
pub async fn publish_runtime() -> anyhow::Result<()> {
    let id = publish(Command::parse()).await?;
    println!("{}", hex::encode(id.0));
    Ok(())
}

async fn publish(command: Command) -> anyhow::Result<BaselineId> {
    let verified = ServerConfiguration::validate(ServerConfiguration::load(&command.config)?)?;
    let settings = verified.inputs();
    let policy = verified
        .application(&command.app)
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
    let (authority, source) = installed_release(release, &policy.manifest, &engine, &inventory)?;

    let profile = BuildProfile {
        engine: engine.clone(),
        module: source.policy.clone(),
    };
    let producer = {
        let key = Zeroizing::new(read_private_file(&command.signing_key, 4097)?);
        RuntimePublication::authorize(authority.clone(), profile, &key)?
    };
    // SAFETY: the operator selects this private installation and its signing
    // pin independently of any package. Only the offline writer can
    // install immutable releases.
    let release = unsafe { artifacts::offline(&settings.data_dir, authority)? };
    if let Some(installed) = release.installed(&engine)? {
        return Ok(installed);
    }
    let destination = release.into_publisher();
    // SAFETY: this cache is inside the operator-owned installation and only
    // the trusted compiler populates it.
    let cache = unsafe {
        NativeStorage::from_trusted_directory(settings.data_dir.join("runtime-compiler"))?
    };
    let request = BaselineRequest { source, limits };
    Ok(producer.publish(request, &cache, &destination).await?)
}
