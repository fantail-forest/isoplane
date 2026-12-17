#![forbid(unsafe_code)]

use clap::Parser;
use std::path::PathBuf;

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
    let id = isoplane_standalone::offline::publish_runtime(
        &command.config,
        &command.app,
        &command.signing_key,
    )
    .await?;
    println!("{}", hex::encode(id.0));
    Ok(())
}
