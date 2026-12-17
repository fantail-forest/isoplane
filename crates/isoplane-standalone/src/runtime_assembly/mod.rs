//! Process startup is linear. Only the supervisor owns the installation,
//! and each accept task receives its own listener and its direct dependencies.
mod supervision;
#[cfg(any(test, feature = "test-util"))]
pub mod testing;

use crate::{
    capacity::{CapacityLimits, LocalExecutionCapacity},
    cli::ServeArgs,
    configuration::{CommandInputs, ServerConfiguration, ValidatedConfiguration},
    control_channel::{ControlChannel, OperatorBinding, OperatorSocket, Server, StartupReport},
    ingress_capacity::{IngressCapacityPolicy, ListenerSettings},
    observation::{self, LocalExecutionObserver, TelemetryError},
};
use anyhow::Context;
use isoplane_contracts::{dispatch::InvocationDispatcher, lifecycle::ApplicationLifecycle};
use isoplane_execution::execution_engine::{
    ExecutionConfig, ExecutionEngine, ExecutionServices, ShutdownStatus,
};
use isoplane_ingress::{HTTPServer, IngressMetrics};
use isoplane_local::{
    artifacts::LocalArtifactStore,
    catalog::{DeploymentRecords, RoutePublication, StartupGuard},
};
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
use isoplane_sandbox::wasm_sandbox::{
    network::{DestinationPolicy, OutboundConnections},
    WasmSandbox,
};
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
use std::{
    future::Future,
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::OnceCell};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// Execute a foreground serve command, including its static validation modes.
pub async fn serve(
    args: ServeArgs,
    signal: impl Future<Output = io::Result<()>>,
) -> anyhow::Result<()> {
    let verified = ServerConfiguration::serving(&args)?;
    if args.print_config || args.check {
        let capacity =
            IngressCapacityPolicy::derive(&verified, getrlimit(Resource::Nofile).maximum)?;
        if args.print_config {
            println!("# Public HTTP capacity at the hard open-file limit: {capacity}");
            println!("{}", toml::to_string_pretty(verified.inputs())?);
        } else {
            println!("ok: static host configuration");
        }
        return Ok(());
    }
    let settings = verified.shared_inputs();
    let timeout = Duration::from_millis(settings.trace_limits.flush_timeout_ms.get());
    let export = tokio::task::spawn_blocking(move || {
        observation::init_with_limits(
            !args.plain_logs,
            std::io::stderr,
            &settings.node,
            settings.otlp_logs_endpoint.as_ref(),
            settings.otlp_traces_endpoint.as_ref(),
            settings.trace_limits,
        )
    })
    .await??;
    let result = RuntimeAssembly::run(verified, signal).await;
    let flushed = export.finish(timeout).await;
    if let Err(error) = &flushed {
        eprintln!("telemetry shutdown failed: {error}");
    }
    result.and(flushed.map_err(Into::into))
}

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

struct RuntimeAssembly {
    settings: Arc<CommandInputs>,
    limits: ListenerSettings,
    capacity: Arc<LocalExecutionCapacity>,
    observer: Arc<LocalExecutionObserver>,
    engine: Arc<ExecutionEngine>,
    routes: Arc<RoutePublication>,
    http: Arc<HTTPServer>,
    commands: Arc<ControlChannel<Server>>,
    stop: CancellationToken,
    accepting: TaskTracker,
    completed: OnceCell<Result<(), ShutdownFailure>>,
    #[cfg(any(test, feature = "test-util"))]
    sandbox: Arc<WasmSandbox>,
    #[cfg(any(test, feature = "test-util"))]
    images: Arc<LocalArtifactStore>,
}

// On startup failure Rust drops fields in declaration order. Worker
// ownership ends before the socket path and daemon lease, then exclusion.
struct Bound {
    runtime: RuntimeAssembly,
    startup: Startup,
}

struct Startup {
    control: Option<std::os::unix::net::UnixListener>,
    _binding: OperatorBinding,
    exclusion: Option<StartupGuard>,
}

impl Startup {
    fn control(&mut self) -> anyhow::Result<OperatorSocket> {
        let socket = self
            .control
            .take()
            .context("operator listener already started")?;
        Ok(OperatorSocket::attach(socket)?)
    }
}

#[derive(Clone, Debug, thiserror::Error)]
enum ShutdownFailure {
    #[error("execution cleanup failed")]
    Workers,
    #[error("execution observation deadline out of range")]
    Deadline,
    #[error(transparent)]
    Observation(Arc<TelemetryError>),
}

impl RuntimeAssembly {
    async fn run(
        verified: ValidatedConfiguration,
        signal: impl Future<Output = io::Result<()>>,
    ) -> anyhow::Result<()> {
        raise_and_log_open_file_limit();
        let limits = IngressCapacityPolicy::derive(&verified, getrlimit(Resource::Nofile).current)?;
        let inputs = verified.inputs();
        let public = TcpListener::bind(inputs.proxy.listen)
            .await
            .with_context(|| format!("binding application listener {}", inputs.proxy.listen))?;
        let diagnostics = TcpListener::bind(inputs.admin.listen)
            .await
            .with_context(|| format!("binding diagnostic listener {}", inputs.admin.listen))?;
        let destinations = Arc::new(inputs.egress.clone());
        let mut bound =
            tokio::task::spawn_blocking(move || Self::assemble(verified, limits, destinations))
                .await??;
        let result=async {
            let runtime=&bound.runtime;
            let operator=bound.startup.control()?;
            let report=runtime.reconcile(&mut bound.startup).await?;
            let listeners=runtime.listen(public,diagnostics,operator,&mut bound.startup);
            tracing::info!(node=%runtime.settings.node,proxy=%runtime.settings.proxy.listen,apps=report.restored,"local host serving");
            runtime.supervise(listeners,signal).await
        }.await;
        let cleanup = bound.runtime.shutdown().await;
        drop(bound);
        result.and(cleanup.map_err(Into::into))
    }

    fn assemble(
        verified: ValidatedConfiguration,
        limits: ListenerSettings,
        destinations: Arc<dyn DestinationPolicy>,
    ) -> anyhow::Result<Bound> {
        let settings = verified.shared_inputs();
        let records = DeploymentRecords::open(&settings.data_dir)?;
        let routes = Arc::new(RoutePublication::installed(
            records.clone(),
            &settings.owner,
            settings.max_applications,
        ));
        let exclusion = routes.begin_startup()?;
        let daemon = records.daemon()?;
        let (binding, control) = OperatorBinding::bind(daemon)?;
        let sandbox = Arc::new(WasmSandbox::new(verified.profile())?);
        let inventory = ServerConfiguration::inventory(&verified)?;
        let pins = inventory
            .as_ref()
            .map(|inventory| inventory.policies(&settings.apps, &sandbox))
            .transpose()?
            .unwrap_or_default();
        let outgoing = OutboundConnections::system(settings.connection_limits()?)?
            .with_destinations(destinations);
        let services = ExecutionServices::new(Arc::new(outgoing));
        #[cfg(feature = "rust-guests")]
        let services = services.with_inline_response_bytes(settings.network.inline_response_bytes);
        // SAFETY: only the installation's private compiler registry can
        // supply native outputs, each verified against the admitted inputs.
        let images = Arc::new(unsafe {
            LocalArtifactStore::installed(&records, &settings.owner, sandbox.clone(), pins)
        }?);
        let capacity = Arc::new(LocalExecutionCapacity::new(CapacityLimits::server(
            &settings,
        )));
        let observer = Arc::new(LocalExecutionObserver::new(Default::default())?);
        let engine = ExecutionEngine::start(
            ExecutionConfig {
                response_queue_bytes: settings.response_queue_bytes,
                ..settings.host.execution.clone()
            },
            Arc::new(services),
            capacity.clone(),
            observer.clone(),
            images.clone(),
        )?;
        let lifecycle: Arc<dyn ApplicationLifecycle> = engine.clone();
        let names: Vec<_> = settings
            .apps
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        let inputs = crate::control_channel::OperatorInputs {
            owner: settings.owner.clone(),
            memory_ceiling: settings.engine.memory_limit_mib << 20,
            applications: settings.apps.clone(),
            inventory,
            selected: isoplane_local::catalog::LocalApplicationCatalog::startup(
                &records,
                &settings.owner,
                &names,
            ),
            candidates: isoplane_local::catalog::LocalApplicationCatalog::candidates(&records),
        };
        let commands = Arc::new(ControlChannel::server(
            inputs,
            images.clone(),
            lifecycle,
            routes.clone(),
        ));
        let catalog: Arc<dyn ApplicationMetadataSource> = routes.catalog();
        let dispatch: Arc<dyn InvocationDispatcher> = engine.clone();
        let ingress = Arc::new(IngressMetrics::new());
        observer.attach(engine.counters(), ingress.clone(), capacity.start_gauge())?;
        let http = HTTPServer::new(
            catalog,
            dispatch,
            ingress,
            limits.requests,
            observer.clone(),
        );
        Ok(Bound {
            runtime: Self {
                settings,
                limits,
                capacity,
                observer,
                engine,
                routes,
                http,
                commands,
                stop: CancellationToken::new(),
                accepting: TaskTracker::new(),
                completed: OnceCell::new(),
                #[cfg(any(test, feature = "test-util"))]
                sandbox,
                #[cfg(any(test, feature = "test-util"))]
                images,
            },
            startup: Startup {
                control: Some(control),
                _binding: binding,
                exclusion: Some(exclusion),
            },
        })
    }

    async fn reconcile(&self, startup: &mut Startup) -> anyhow::Result<StartupReport> {
        let guard = startup
            .exclusion
            .as_mut()
            .context("missing installation startup guard")?;
        self.commands.reconcile(guard).await.map_err(|error| {
            guard.rollback();
            error.into()
        })
    }

    fn request_stop(&self) {
        self.stop.cancel();
        self.http.shutdown();
        self.capacity.close();
    }

    async fn shutdown(&self) -> Result<(), ShutdownFailure> {
        self.request_stop();
        self.completed
            .get_or_init(|| async {
                self.accepting.close();
                self.accepting.wait().await;
                self.http.wait_for_shutdown().await;
                self.routes.shutdown().await;
                let workers = self.engine.shutdown().await;
                let timeout =
                    Duration::from_millis(self.settings.trace_limits.flush_timeout_ms.get());
                let deadline = Instant::now()
                    .checked_add(timeout)
                    .ok_or(ShutdownFailure::Deadline)?;
                let flush = self.observer.flush(deadline).await;
                if let Err(error) = &flush {
                    tracing::error!(%error,"execution observation flush failed");
                }
                if workers != ShutdownStatus::Stopped {
                    return Err(ShutdownFailure::Workers);
                }
                flush.map_err(|error| ShutdownFailure::Observation(Arc::new(error)))
            })
            .await
            .clone()
    }
}
