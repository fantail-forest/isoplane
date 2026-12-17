#![forbid(unsafe_code)]

use anyhow::Context;
use clap::Parser;
use isoplaned::cli::{Args, Command};
use isoplaned::configuration::{ServerConfiguration, ValidatedConfiguration};
use isoplaned::ingress_capacity::IngressCapacityPolicy;
use isoplaned::node::Node;
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

/// Raise the open-file soft limit to the hard limit, which needs no
/// privilege. Every mapped template holds its `.cwasm` open and every
/// outbound connection holds a socket, so the default soft limit of 1024 is
/// the first ceiling a dense node meets. The hard limit is the
/// administrator's and is not touched.
fn raise_and_log_open_file_limit() {
    let limit = getrlimit(Resource::Nofile);
    if limit.current == limit.maximum {
        tracing::info!(
            soft = limit.current,
            hard = limit.maximum,
            "RLIMIT_NOFILE soft limit is already its hard limit"
        );
        return;
    }
    let raised = Rlimit {
        current: limit.maximum,
        maximum: limit.maximum,
    };
    match setrlimit(Resource::Nofile, raised) {
        Ok(()) => tracing::info!(
            from = limit.current,
            soft = raised.current,
            hard = raised.maximum,
            "raised RLIMIT_NOFILE soft limit to its hard limit"
        ),
        Err(error) => tracing::warn!(
            %error,
            soft = limit.current,
            hard = limit.maximum,
            "could not raise RLIMIT_NOFILE soft limit; keeping it"
        ),
    }
}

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
            let cancelled = cancellation.clone();
            let signal = tokio::spawn(async move {
                if let Err(error) = termination().await {
                    eprintln!("reading shutdown signal: {error}");
                }
                cancelled.cancel();
            });
            let result = isoplaned::deployment::DeploymentProducer::deploy(
                isoplaned::deployment::DeployRequest {
                    configuration: &cfg,
                    application: &args.app,
                    bundle: &args.bundle,
                    stop: &cancellation,
                },
            )
            .await;
            signal.abort();
            let deployed = result?;
            println!("{}", serde_json::to_string(&deployed)?);
            Ok(())
        }
        Command::Serve(args) => {
            let verified = ServerConfiguration::serving(&args)?;
            let cfg = verified.inputs();
            if args.print_config || args.check {
                let capacity =
                    IngressCapacityPolicy::derive(&verified, getrlimit(Resource::Nofile).maximum)?;
                if args.print_config {
                    println!("# Public HTTP capacity at the hard open-file limit: {capacity}");
                    println!("{}", toml::to_string_pretty(&cfg)?);
                } else {
                    println!("ok: static host configuration");
                }
                return Ok(());
            }
            let logging_cfg = cfg.clone();
            let logging = tokio::task::spawn_blocking(move || {
                isoplaned::observation::init_with_limits(
                    !args.plain_logs,
                    std::io::stderr,
                    &logging_cfg.node,
                    logging_cfg.otlp_logs_endpoint.as_ref(),
                    logging_cfg.otlp_traces_endpoint.as_ref(),
                    logging_cfg.trace_limits,
                )
            })
            .await??;
            let result = run_node(verified).await;
            let export = tokio::task::spawn_blocking(move || logging.shutdown()).await?;
            if let Err(error) = export {
                eprintln!("telemetry shutdown failed: {error}");
                if result.is_ok() {
                    return Err(error.into());
                }
            }
            result
        }
    }
}

async fn termination() -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! { result = tokio::signal::ctrl_c() => result, _ = terminate.recv() => Ok(()) }
}

async fn run_node(verified: ValidatedConfiguration) -> anyhow::Result<()> {
    let cfg = verified.inputs();
    raise_and_log_open_file_limit();
    let ingress = IngressCapacityPolicy::derive(&verified, getrlimit(Resource::Nofile).current)?;
    let proxy = tokio::net::TcpListener::bind(cfg.proxy.listen)
        .await
        .with_context(|| format!("binding application listener {}", cfg.proxy.listen))?;
    let diagnostics = tokio::net::TcpListener::bind(cfg.admin.listen)
        .await
        .with_context(|| format!("binding diagnostic listener {}", cfg.admin.listen))?;
    let destinations = std::sync::Arc::new(cfg.egress.clone());
    let node = tokio::task::spawn_blocking(move || Node::assemble(verified, ingress, destinations))
        .await??;
    let result = async {
        node.restore_installed().await?;
        tracing::info!(node = %node.cfg.node, proxy = %node.cfg.proxy.listen, apps = node.cfg.apps.len(), "local host serving");
        serve_node(node.clone(), proxy, diagnostics, termination()).await
    }.await;
    node.shutdown();
    let completion = node.wait_for_shutdown().await;
    let joined = tokio::task::spawn_blocking(move || drop(node)).await;
    // Always finish shutdown. A prior serving fault is the primary error.
    result?;
    completion?;
    joined?;
    Ok(())
}

async fn serve_node(
    node: std::sync::Arc<Node>,
    proxy_listener: tokio::net::TcpListener,
    admin_listener: tokio::net::TcpListener,
    stop: impl std::future::Future<Output = std::io::Result<()>>,
) -> anyhow::Result<()> {
    let admin_stop = tokio_util::sync::CancellationToken::new();
    let admin_connections = tokio_util::task::TaskTracker::new();
    let mut listeners = tokio::task::JoinSet::new();
    listeners.spawn(node.clone().serve(proxy_listener));
    listeners.spawn(isoplaned::http::serve_until(
        node.clone(),
        admin_listener,
        admin_stop.clone(),
        admin_connections.clone(),
    ));

    let result = tokio::select! {
        result = listeners.join_next() => match result {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(error.into()),
            None => Ok(()),
        },
        result = stop => result.map_err(Into::into),
    };
    tracing::info!("stopping listeners and cancelling transports");
    node.shutdown();
    admin_stop.cancel();
    let mut result = result;
    while let Some(listener) = listeners.join_next().await {
        let stopped = match listener {
            Ok(stopped) => stopped,
            Err(error) => Err(error.into()),
        };
        if let Err(error) = stopped {
            tracing::error!(error = %error, "listener failed during shutdown");
            if result.is_ok() {
                result = Err(error);
            }
        }
    }
    node.wait_for_shutdown().await?;
    admin_connections.close();
    admin_connections.wait().await;
    tracing::info!("listeners and transports stopped");
    result
}
