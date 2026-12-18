#![forbid(unsafe_code)]

use crate::{
    configuration::ServerConfiguration,
    deployment::{DeployRequest, DeploymentProducer},
};
use clap::{Parser, Subcommand};
use std::io;
use std::path::PathBuf;
use tokio::signal::unix::{signal, SignalKind};

/// Local host entry point.
#[derive(Parser, Debug)]
#[command(
    name = "isoplaned",
    version,
    about = "Serve and deploy trusted applications on one local host"
)]
struct Args {
    /// Operation performed on this host.
    #[command(subcommand)]
    command: Command,
}

/// Local operations; no remote deployment transport is implied.
#[derive(Subcommand, Debug)]
enum Command {
    /// Serve configured applications in the foreground.
    Serve(ServeArgs),
    /// Deploy a portable bundle. On a running host, the first activation selects it.
    Deploy(DeployArgs),
}

/// Foreground host options.
#[derive(clap::Args, Debug)]
pub(crate) struct ServeArgs {
    /// Host configuration file; relative paths resolve beside this file.
    #[arg(long, value_name = "PATH")]
    pub(crate) config: PathBuf,
    /// Validate static configuration without opening or changing installation state.
    #[arg(long, conflicts_with = "print_config")]
    pub(crate) check: bool,
    /// Print merged nonsecret configuration without starting services.
    #[arg(long)]
    pub(crate) print_config: bool,
    /// Use human-readable logs instead of JSON.
    #[arg(long)]
    pub(crate) plain_logs: bool,
    /// Full dispatch-event endpoint; flag overrides environment, then file.
    #[arg(long, env = "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", hide_env_values = true)]
    pub(crate) otlp_logs_endpoint: Option<std::ffi::OsString>,
    /// Full lifecycle-trace endpoint; flag overrides environment, then file.
    #[arg(
        long,
        env = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        hide_env_values = true
    )]
    pub(crate) otlp_traces_endpoint: Option<std::ffi::OsString>,
}

/// Local bundle deployment options.
#[derive(clap::Args, Debug)]
struct DeployArgs {
    /// Host configuration file.
    #[arg(long, value_name = "PATH")]
    config: PathBuf,
    /// Configured application receiving this bundle.
    #[arg(long)]
    app: String,
    /// Portable IL archive built by `isoplane bundle`.
    #[arg(long, value_name = "FILE")]
    bundle: PathBuf,
}

/// Run the operator command selected by the isoplaned arguments.
pub fn run() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(crate::ingress_capacity::IngressCapacityPolicy::workers().listener)
        .enable_all()
        .build()?
        .block_on(command())
}

async fn command() -> anyhow::Result<()> {
    match Args::parse().command {
        Command::Deploy(args) => {
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .try_init()
                .map_err(|error| anyhow::anyhow!("initialize deployment logging: {error}"))?;
            let cancellation = tokio_util::sync::CancellationToken::new();
            let deployed = async {
                let path = args.config;
                let cfg =
                    tokio::task::spawn_blocking(move || ServerConfiguration::load(&path)).await??;
                // Deployment diagnostics already include the phase and cause.
                DeploymentProducer::deploy(DeployRequest {
                    configuration: cfg,
                    application: &args.app,
                    bundle: &args.bundle,
                    stop: &cancellation,
                })
                .await
                .map_err(|error| anyhow::Error::msg(error.to_string()))
            };
            tokio::pin!(deployed);
            let result = tokio::select! {
                biased;
                read=termination()=> {
                    if let Err(error)=read {
                        eprintln!("reading shutdown signal: {error}");
                    }
                    cancellation.cancel();
                    // Selection can already be committed. Finish the same
                    // handoff and preserve its actual result.
                    deployed.await
                }
                result=&mut deployed=>result,
            }?;
            println!("{}", serde_json::to_string(&result)?);
            Ok(())
        }
        Command::Serve(args) => crate::runtime_assembly::serve(args, termination()).await,
    }
}

fn termination() -> impl std::future::Future<Output = io::Result<()>> {
    // Install both handlers before the first potentially long startup read.
    let signals = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    );
    async move {
        let (mut interrupt, mut terminate) = (signals.0?, signals.1?);
        tokio::select! {
            event=interrupt.recv()=>event.ok_or_else(||io::Error::other("SIGINT stream closed")),
            event=terminate.recv()=>event.ok_or_else(||io::Error::other("SIGTERM stream closed")),
        }
    }
}
