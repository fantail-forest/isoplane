//! Native owner of a single loopback project, its route and its workers.
mod activation;
mod capacity;
mod changes;
mod project;

mod events;
pub(crate) mod runtime;
use activation::ActiveRevision;
use changes::Changes;
pub(crate) use events::EventOutput;
use events::Events;
pub use events::SessionEvent;
use project::{Build, PreparedRevision, Project};

use isoplane_contracts::{
    config::DEFAULT_PROXY_PORT,
    dispatch::MatchDeadline,
    identity::{GuestSettings, InvalidSettings},
    observation::ExecutionObserver,
};
use isoplane_ingress::{
    http_server::{default_body_idle_secs, IncomingConnections, ListenerSettings, RoutePublisher},
    HTTPServer, IngressMetrics,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};
use tokio::{net::TcpListener, task::JoinSet};

/// A failed session call. A rejected reload of a running project is
/// reported asynchronously through [SessionEvent] instead.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct SessionError(#[from] Failure);

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("local session was already started")]
    AlreadyStarted,
    #[error("local session has stopped")]
    Stopped,
    #[error("{0}")]
    Project(&'static str),
    #[error(transparent)]
    Identity(#[from] rand::rand_core::OsError),
    #[error("another local development session owns this application: {0}")]
    Busy(#[source] std::io::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Filter(#[from] tracing_subscriber::filter::ParseError),
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Endpoint(#[from] crate::debug::DebugError),
    #[error("local preparation failed: {0}")]
    InitialBuild(#[from] project::BuildError),
    #[error("local host startup failed: {0}")]
    Startup(#[from] activation::StartupError),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
    #[error("execution cleanup failed")]
    Cleanup,
}

/// What a local session runs and where it keeps its files.
/// The native adapter decodes these inputs once per build, including
/// its private compilation directories.
pub struct Options {
    pub(crate) manifest: isoplane_contracts::config::AppManifest,
    pub(crate) state_directory: PathBuf,
    pub(crate) runtime_library: PathBuf,
    pub(crate) compilation_directory: PathBuf,
    pub(crate) runtime_cache_directory: PathBuf,
    /// The developer machine's trusted roots, exported by the CLI as PEM.
    pub(crate) machine_roots: Option<PathBuf>,
    // Report configuration errors with preparation, after checking the project
    // and package. A failed reload must leave the current revision serving.
    pub(crate) configuration: Result<GuestSettings, InvalidSettings>,
    pub(crate) log_filter: String,
    pub(crate) port: Option<u16>,
    pub(crate) debug_endpoint: Option<SocketAddr>,
    /// The application package loaded by the shared runtime.
    pub(crate) package: PathBuf,
}

/// One run of a loopback host. Share this handle with the reload and stop
/// callers while the thread in [Self::run] owns the project and its port.
#[derive(Default)]
pub struct DevelopmentSession {
    changes: Arc<Changes>,
}

impl DevelopmentSession {
    /// Create a single-use session without opening a project or a listener.
    pub fn new() -> Self {
        Self::default()
    }

    /// Request shutdown. The running call joins the workers and event handlers.
    pub fn stop(&self) {
        self.changes.stop()
    }

    /// Offer a build to the running session. Completion is reported as a session event.
    pub fn reload(&self, wasm: &[u8], options: Options) -> Result<(), SessionError> {
        self.changes
            .offer(Build {
                wasm: wasm.into(),
                options,
            })
            .map_err(SessionError::from)
    }

    /// Serve one project until stopped. Call on a thread outside a Tokio
    /// runtime. Workers may report concurrently. All callbacks have
    /// returned by the time this method returns.
    pub fn run(
        &self,
        wasm: &[u8],
        options: Options,
        report: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Result<(), SessionError> {
        self.changes.begin()?;
        let run = || {
            if self.changes.stopped() {
                return Ok(());
            }
            #[cfg(feature = "local-debug")]
            if let Some(endpoint) = options.debug_endpoint {
                crate::debug::DebugSession::validate(endpoint)?;
            }
            let mut project = Project::open(&options)?;
            // Runtime destruction joins any uninterruptible compiler work.
            // Revoke the callback and join concurrent emitters before unlock.
            let output = EventOutput::new(report);
            let events = output.emitter();
            let filter = options.log_filter.clone();
            let initial = Build {
                wasm: wasm.into(),
                options,
            };
            events.run(
                project.listener_threads(),
                &filter,
                self.serve(&mut project, initial, events),
            )
        };
        let result = run();
        self.stop();
        result.map_err(SessionError::from)
    }

    async fn serve(
        &self,
        project: &mut Project,
        initial: Build,
        events: &Events,
    ) -> Result<(), Failure> {
        let port = initial.options.port.unwrap_or(DEFAULT_PROXY_PORT);
        let endpoint = initial.options.debug_endpoint;
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let url = format!("http://{}", socket.local_addr()?);
        let prepared = project
            .prepare(initial, endpoint, self.changes.stop_signal())
            .await;
        if self.changes.stopped() {
            return Ok(());
        }
        let prepared = prepared?;
        let connections = IncomingConnections::new(ListenerSettings {
            socket,
            limits: Default::default(),
            body_idle_secs: default_body_idle_secs(),
        });
        let (reports, rx) = tokio::sync::mpsc::channel(256);
        let observer = tokio::spawn(events::observe(rx));
        let reports: Arc<dyn ExecutionObserver> = Arc::new(reports);
        let (server, routes) = HTTPServer::reloadable(
            Arc::new(IngressMetrics::new()),
            Default::default(),
            reports.clone(),
        );
        let mut host = ProjectHost {
            project,
            events,
            url,
            routes,
            reports,
            changes: self.changes.clone(),
        };
        let result = host.listen(prepared, connections, server).await;
        drop(host);
        let observed = observer.await;
        result?;
        observed?;
        Ok(())
    }
}

/// One listener and one observer span every generation. Replacement owns
/// no route while starting and cannot publish before the previous engine exits.
struct ProjectHost<'a> {
    project: &'a mut Project,
    events: &'a Events,
    url: String,
    routes: RoutePublisher,
    reports: Arc<dyn ExecutionObserver>,
    changes: Arc<Changes>,
}

impl ProjectHost<'_> {
    async fn listen(
        &mut self,
        prepared: PreparedRevision,
        connections: IncomingConnections,
        server: HTTPServer,
    ) -> Result<(), Failure> {
        let Some(active) = self.start(prepared).await? else {
            return Ok(());
        };
        let changes = self.changes.clone();
        let intake = tokio::spawn(accept(
            connections,
            server,
            changes.stop_signal(),
            move || changes.attached(),
        ));
        let result = self.publish_revisions(active).await;
        self.changes.stop();
        let joined = intake.await;
        result?;
        joined?;
        Ok(())
    }

    async fn start(
        &mut self,
        prepared: PreparedRevision,
    ) -> Result<Option<ActiveRevision>, Failure> {
        if self.changes.stopped() {
            return Ok(None);
        }
        let active =
            ActiveRevision::start(prepared, self.reports.clone(), self.changes.on_idle()).await?;
        if self.changes.publish(&active, &mut self.routes) {
            Ok(Some(active))
        } else {
            active.shutdown().await?;
            Ok(None)
        }
    }

    async fn publish_revisions(&mut self, mut active: ActiveRevision) -> Result<(), Failure> {
        self.events.emit(SessionEvent::Ready {
            app: self.project.name().to_owned(),
            url: self.url.clone(),
        });
        loop {
            let attached = self.changes.attached();
            let replacement = self.changes.replacement(self.project, self.events).await;
            self.routes.withdraw();
            active.shutdown().await?;
            let Some(next) = replacement else {
                return Ok(());
            };
            let Some(started) = self.start(next).await? else {
                return Ok(());
            };
            active = started;
            let app = self.project.name().to_owned();
            let url = self.url.clone();
            self.events.emit(if attached && !self.changes.attached() {
                SessionEvent::DebuggerDetached { app, url }
            } else {
                SessionEvent::Reloaded { app, url }
            });
        }
    }
}

async fn accept(
    connections: IncomingConnections,
    server: HTTPServer,
    stop: tokio_util::sync::CancellationToken,
    debugging: impl Fn() -> bool,
) {
    let mut serving = JoinSet::new();
    connections
        .listen(&stop, |connection| {
            // Reap finished tasks without cancelling a pending socket permit
            // or restarting accept backoff when a previous client disconnects.
            while let Some(result) = serving.try_join_next() {
                if let Err(error) = result {
                    tracing::warn!(%error, "local connection task failed");
                }
            }
            let connection = if debugging() {
                connection.single_request(MatchDeadline::None)
            } else {
                connection
            };
            let server = server.clone();
            serving.spawn(async move {
                if let Err(error) = server.serve(connection).await {
                    tracing::debug!(%error, "local connection closed");
                }
            });
        })
        .await;
    server.shutdown();
    while let Some(result) = serving.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error,"local connection failed during shutdown")
        }
    }
    server.wait_for_shutdown().await;
}
