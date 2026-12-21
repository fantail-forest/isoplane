//! The offline command composes the trusted runtime builder with a local
//! release writer. Neither service startup nor deployment runs this path.
#![deny(unsafe_op_in_unsafe_fn)]

use clap::Parser;
use isoplane_local::{artifacts, read_private_file};
use isoplane_runtime_build::{
    baseline::NativeStorage, runtime_publication::RuntimePublication,
    runtime_validation::BuildProfile,
};
use isoplane_standalone::ApprovedRelease;
use std::path::{Path, PathBuf};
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let command = Command::parse();
    let inputs = ApprovedRelease::load(&command.config, &command.app)?;
    let id = publish(inputs, &command.signing_key).await?;
    println!("{}", hex::encode(id.0));
    Ok(())
}

async fn publish(
    inputs: ApprovedRelease,
    signing_key: &Path,
) -> anyhow::Result<isoplane_contracts::identity::BaselineId> {
    let ApprovedRelease {
        data_dir,
        authority,
        engine,
        request,
        ..
    } = inputs;
    let profile = BuildProfile {
        engine: engine.clone(),
        module: request.source.policy.clone(),
    };
    let producer = {
        let key = Zeroizing::new(read_private_file(signing_key, 4097)?);
        RuntimePublication::authorize(authority.clone(), profile, &key)?
    };
    // SAFETY: the operator selects this private installation and its signing
    // pin independently of any package. Only the offline writer can
    // install immutable releases.
    let release = unsafe { artifacts::offline(&data_dir, authority)? };
    if let Some(installed) = release.installed(&engine)? {
        return Ok(installed);
    }
    let destination = release.into_publisher();
    // SAFETY: this cache is inside the operator-owned installation and only
    // the trusted compiler populates it.
    let cache =
        unsafe { NativeStorage::from_trusted_directory(data_dir.join("runtime-compiler"))? };
    Ok(producer.publish(request, &cache, &destination).await?)
}
