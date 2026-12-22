//! Process startup is linear. Only the supervisor owns the installation,
//! and each accept task receives its own listener and its direct dependencies.
mod releases;
#[cfg(feature = "offline-publication")]
pub(crate) use releases::installed as installed_release;
mod supervision;
#[cfg(any(test, feature = "test-util"))]
pub(crate) mod testing;

use crate::{
    capacity::{CapacityLimits, LocalExecutionCapacity},
    cli::ServeArgs,
    configuration::{
        ApplicationPolicy, DiagnosticListener, ServerConfiguration, ValidatedConfiguration,
    },
    control_channel::{
        BoundSocket, ControlChannel, OperatorBinding, OperatorSocket, Restoring, Server,
        StartupReport,
    },
    ingress_capacity::{IngressCapacityPolicy, PublicCapacity},
    memory_pressure::MemoryPressureMonitor,
    observation::{LocalExecutionObserver, TelemetryError},
};
use anyhow::Context;
use isoplane_contracts::{dispatch::InvocationDispatcher, lifecycle::ApplicationLifecycle};
use isoplane_ingress::{HTTPServer, IngressMetrics};
use isoplane_local::artifacts::ArtifactRetirements;
use isoplane_local::catalog::{
    self, AdmittedPackage, InstallationRequest, RoutePublication, StagedRevision, StartupGuard,
};
use isoplane_sandbox::wasm_sandbox::{
    CaptureError, ConnectionSettings, DestinationPolicy, WasmSandbox,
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
use {
    isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine, ShutdownStatus},
    isoplane_sandbox::wasm_sandbox::OperationServices,
};

fn local_capacity(verified: &ValidatedConfiguration) -> Arc<LocalExecutionCapacity> {
    let inputs = verified.inputs();
    let execution = &inputs.host;
    Arc::new(LocalExecutionCapacity::new(CapacityLimits {
        instances: inputs.engine.max_instances,
        instances_per_application: execution.instances_per_application,
        requests_per_instance: execution.requests_per_instance.get(),
        memory_per_instance: verified.profile().max_memory_bytes,
        workers: execution.exec_threads,
    }))
}

type PreparationService = Box<dyn ApplicationLifecycle<Option<Arc<CaptureError>>>>;

/// Assemble just the resources required for an installation. Use the same
/// sandbox and capacity policy as serving, without starting listeners, a
/// scheduler or a serving registry. Only a staged provider can be bound.
pub(crate) fn deployment(
    verified: &ValidatedConfiguration,
    app: &ApplicationPolicy,
    limits: isoplane_contracts::capacity::InitializationLimits,
    package: &AdmittedPackage,
    stop: CancellationToken,
) -> Result<
    (
        InstallationRequest,
        impl FnOnce(&StagedRevision) -> PreparationService,
    ),
    crate::configuration::ConfigurationError,
> {
    let engine = Arc::new(WasmSandbox::new(verified.profile().clone())?);
    let release = app
        .runtime_release
        .as_ref()
        .map(|pin| {
            releases::bind(pin, &app.manifest, &engine, package.module.clone())
                .map(|(authority, _)| authority)
        })
        .transpose()?;
    let request = InstallationRequest {
        network: crate::configuration::initialization_network(
            verified.inputs(),
            &app.manifest,
            Vec::new(),
        ),
        policy: app.manifest.clone(),
        limits,
        engine,
        release,
    };
    let capacity = local_capacity(verified);
    Ok((
        request,
        move |stage: &StagedRevision| -> PreparationService {
            Box::new(ExecutionEngine::producer(
                capacity,
                stage.artifacts(),
                Arc::new(isoplane_sandbox::wasm_sandbox::NetworkAuthority::system),
                &stop,
            ))
        },
    ))
}

/// Execute a foreground serve command, including its static validation modes.
pub(crate) async fn serve(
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
    let (verified, observer) = tokio::task::spawn_blocking(move || {
        let settings = verified.inputs();
        LocalExecutionObserver::for_server(
            !args.plain_logs,
            std::io::stderr,
            &settings.node,
            settings.otlp_logs_endpoint.as_ref(),
            settings.otlp_traces_endpoint.as_ref(),
            settings.trace_limits,
        )
        .map(|observer| (verified, observer))
    })
    .await??;
    RuntimeAssembly::run(verified, Arc::new(observer), signal).await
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
    node: String,
    diagnostics: DiagnosticListener,
    pressure: Arc<MemoryPressureMonitor>,
    flush_timeout: Duration,
    limits: PublicCapacity,
    capacity: Arc<LocalExecutionCapacity>,
    observer: Arc<LocalExecutionObserver>,
    engine: Arc<ExecutionEngine>,
    routes: RoutePublication<catalog::HostRoutes>,
    http: HTTPServer,
    stop: CancellationToken,
    accepting: TaskTracker,
    retirements: ArtifactRetirements,
    completed: OnceCell<Result<(), ShutdownFailure>>,
    #[cfg(any(test, feature = "test-util"))]
    sandbox: Arc<WasmSandbox>,
    #[cfg(any(test, feature = "test-util"))]
    candidates: catalog::CandidateInventory,
}

// On startup failure Rust drops fields in declaration order. Worker
// ownership ends before the socket path and daemon lease, then exclusion.
struct Bound {
    runtime: RuntimeAssembly,
    startup: Startup,
}

struct Startup {
    opening: Option<(BoundSocket, ControlChannel<Restoring>)>,
    _binding: OperatorBinding,
    exclusion: Option<StartupGuard>,
}

/// This value is moved into the operator acceptor. Assembly keeps the
/// socket binding and daemon lease until all owners have stopped.
struct LiveControl {
    /// Keep the startup lease until all three acceptors are ready.
    exclusion: Option<StartupGuard>,
    socket: OperatorSocket,
    channel: ControlChannel<Server>,
}

impl Startup {
    async fn reconcile(&mut self) -> anyhow::Result<(StartupReport, LiveControl)> {
        let (socket, commands) = self.attach()?;
        let guard = self
            .exclusion
            .as_mut()
            .context("missing installation startup guard")?;
        let (report, channel) = commands.reconcile(guard).await?;
        Ok((
            report,
            LiveControl {
                socket,
                channel,
                exclusion: self.exclusion.take(),
            },
        ))
    }

    fn attach(&mut self) -> anyhow::Result<(OperatorSocket, ControlChannel<Restoring>)> {
        let (socket, commands) = self
            .opening
            .take()
            .context("operator listener already started")?;
        Ok((socket.attach()?, commands))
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
    async fn open(
        verified: ValidatedConfiguration,
        observer: Arc<LocalExecutionObserver>,
    ) -> anyhow::Result<(Bound, TcpListener, TcpListener)> {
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
        let bound = tokio::task::spawn_blocking(move || {
            Self::assemble(&verified, limits, destinations, observer)
        })
        .await??;
        Ok((bound, public, diagnostics))
    }

    async fn run(
        verified: ValidatedConfiguration,
        observer: Arc<LocalExecutionObserver>,
        signal: impl Future<Output = io::Result<()>>,
    ) -> anyhow::Result<()> {
        let timeout = verified.inputs().trace_limits.flush_timeout();
        let proxy = verified.inputs().proxy.listen;
        let (mut bound, public, diagnostics) = match Self::open(verified, observer.clone()).await {
            Ok(bound) => bound,
            Err(primary) => {
                if let Err(cleanup) = Self::flush(&observer, timeout).await {
                    eprintln!("telemetry shutdown failed: {cleanup}");
                }
                return Err(primary);
            }
        };
        let result = async {
            let runtime = &bound.runtime;
            let (report, operator) = bound.startup.reconcile().await?;
            let listeners = runtime.listen(public, diagnostics, operator);
            tracing::info!(
                node = %runtime.node, %proxy,
                apps = report.restored, "local host serving"
            );
            runtime.supervise(listeners, signal).await
        }
        .await;
        let cleanup = bound.runtime.shutdown().await;
        drop(bound);
        result.and(cleanup.map_err(Into::into))
    }

    fn assemble(
        verified: &ValidatedConfiguration,
        limits: PublicCapacity,
        destinations: Arc<dyn DestinationPolicy>,
        observer: Arc<LocalExecutionObserver>,
    ) -> anyhow::Result<Bound> {
        let settings = verified.inputs();
        let names: Vec<_> = settings
            .apps
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        let ingress = Arc::new(IngressMetrics::new());
        let providers = catalog::serving(
            &settings.data_dir,
            &settings.owner,
            settings.max_applications,
            &names,
            ingress.route_observer(),
        )?;
        let routes = providers.routes;
        let exclusion = routes.begin_startup()?;
        let daemon = exclusion.daemon()?;
        let (binding, control) = OperatorBinding::bind(daemon)?;
        let sandbox = Arc::new(WasmSandbox::new(verified.profile().clone())?);
        let inventory = ServerConfiguration::inventory(verified)?;
        let approvals = inventory
            .as_ref()
            .map(|inventory| releases::approvals(inventory, &settings.apps, &sandbox))
            .transpose()?
            .unwrap_or_default();
        let outgoing =
            ConnectionSettings::system(verified.connections())?.with_destinations(destinations);
        let retirements = providers.artifacts.retirements();
        #[cfg(not(feature = "rust-guests"))]
        let services = OperationServices::new(outgoing);
        #[cfg(feature = "rust-guests")]
        let services = OperationServices::with_http(
            outgoing,
            Arc::new(isoplane_sandbox::wasm_sandbox::PlainHttp::new(
                settings.network.inline_response_bytes,
            )),
        );
        // SAFETY: only the installation's private compiler registry can
        // supply native outputs, each verified against the admitted inputs.
        let images = unsafe {
            providers
                .artifacts
                .reader(&exclusion, sandbox.clone(), approvals)
        }?;
        let capacity = local_capacity(verified);
        let engine = ExecutionEngine::start(
            ExecutionConfig {
                response_queue_bytes: settings.response_queue_bytes,
                ..settings.host.limits()
            },
            Arc::new(services),
            capacity.clone(),
            observer.clone(),
            images,
        )?;
        let lifecycle: Arc<dyn ApplicationLifecycle> = engine.clone();
        #[cfg(any(test, feature = "test-util"))]
        let candidates = providers.candidates.clone();
        let inputs = crate::control_channel::OperatorInputs {
            owner: settings.owner.clone(),
            memory_ceiling: verified.guest_memory(),
            applications: settings
                .apps
                .iter()
                .map(|app| crate::control_channel::StartupApplication {
                    manifest: app.manifest.clone(),
                    hosts: app.hosts.clone(),
                })
                .collect(),
            sdks: inventory
                .map(|inventory| inventory.into_sdks())
                .unwrap_or_default(),
            selections: providers.startup,
            candidates: providers.candidates,
            restoration: routes.restoration(),
            commands: routes.commands(),
        };
        let commands = ControlChannel::server(inputs, lifecycle);
        let dispatch: Arc<dyn InvocationDispatcher> = engine.clone();
        let observed = ingress.clone();
        observer.attach(
            engine.counters(),
            move || observed.snapshot(),
            capacity.start_gauge(),
        )?;
        let http = HTTPServer::new(
            providers.lookup,
            dispatch,
            ingress,
            limits.requests,
            observer.clone(),
        );
        let engine_control = Arc::downgrade(&engine);
        let pressure = MemoryPressureMonitor::new(engine_control, capacity.clone(), &settings.host);
        Ok(Bound {
            runtime: Self {
                node: settings.node.clone(),
                diagnostics: settings.admin.clone(),
                flush_timeout: settings.trace_limits.flush_timeout(),
                pressure,
                limits,
                capacity,
                observer,
                engine,
                routes,
                http,
                stop: CancellationToken::new(),
                accepting: TaskTracker::new(),
                retirements,
                completed: OnceCell::new(),
                #[cfg(any(test, feature = "test-util"))]
                sandbox,
                #[cfg(any(test, feature = "test-util"))]
                candidates,
            },
            startup: Startup {
                opening: Some((control, commands)),
                _binding: binding,
                exclusion: Some(exclusion),
            },
        })
    }

    fn request_stop(&self) {
        self.stop.cancel();
        self.http.shutdown();
        self.capacity.close();
    }

    async fn flush(
        observer: &LocalExecutionObserver,
        timeout: Duration,
    ) -> Result<(), ShutdownFailure> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(ShutdownFailure::Deadline)?;
        observer
            .flush(deadline)
            .await
            .map_err(|error| ShutdownFailure::Observation(Arc::new(error)))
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
                self.retirements.finish().await;
                let flush = Self::flush(&self.observer, self.flush_timeout).await;
                if let Err(error) = &flush {
                    eprintln!("telemetry shutdown failed: {error}");
                }
                if workers != ShutdownStatus::Stopped {
                    return Err(ShutdownFailure::Workers);
                }
                flush
            })
            .await
            .clone()
    }
}
