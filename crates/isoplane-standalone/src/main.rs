#![forbid(unsafe_code)]

use clap::Parser;
use isoplane_standalone::{
    cli::{Args, Command},
    configuration::ServerConfiguration,
    deployment::{DeployRequest, DeploymentProducer},
};
use std::io;
use tokio::signal::unix::{signal, SignalKind};

fn main() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(isoplane_execution::execution_engine::ThreadAllocation::production().outer)
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    match Args::parse().command {
        Command::Deploy(args) => {
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .try_init()
                .map_err(|error| anyhow::anyhow!("initialize deployment logging: {error}"))?;
            let cfg = ServerConfiguration::load(&args.config)?;
            let cancellation = tokio_util::sync::CancellationToken::new();
            let deployed = DeploymentProducer::deploy(DeployRequest {
                configuration: &cfg,
                application: &args.app,
                bundle: &args.bundle,
                stop: &cancellation,
            });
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
        Command::Serve(args) => isoplane_standalone::serve(args, termination()).await,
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
