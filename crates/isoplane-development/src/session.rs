//! Native owner of a single loopback project, its route and its workers.
mod activation;
mod capacity;
mod changes;
mod project;

mod events;
pub(crate) mod runtime;
use activation::ActiveRevision;
use changes::{Action, Change, Changes};
pub(crate) use events::EventOutput;
use events::Events;
pub use events::SessionEvent;
use project::{Build, PreparedRevision, Project};

use isoplane_contracts::{
    config::DEFAULT_PROXY_PORT, dispatch::MatchDeadline, observation::ExecutionObserver,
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
    pub(crate) configuration: std::collections::BTreeMap<String, String>,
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
                wasm: wasm.to_vec(),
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
            if self.changes.cancellation().is_cancelled() {
                return Ok(());
            }
            #[cfg(feature = "local-debug")]
            if let Some(endpoint) = options.debug_endpoint {
                crate::debug::DebugSession::validate(endpoint)?;
            }
            let project = Project::new(&options)?;
            let mut lock = project.lock()?;
            let _owner = lock.try_write().map_err(Failure::Busy)?;
            // Runtime destruction joins any uninterruptible compiler work.
            // Revoke the callback and join concurrent emitters before unlock.
            let output = EventOutput::new(report);
            let events = output.emitter();
            let filter = options.log_filter.clone();
            let initial = Build {
                wasm: wasm.to_vec(),
                options,
            };
            events.run(
                project.listener_threads(),
                &filter,
                self.serve(project, initial, events),
            )
        };
        let result = run();
        self.stop();
        result.map_err(SessionError::from)
    }

    async fn serve(
        &self,
        mut project: Project,
        initial: Build,
        events: &Events,
    ) -> Result<(), Failure> {
        let port = initial.options.port.unwrap_or(DEFAULT_PROXY_PORT);
        let endpoint = initial.options.debug_endpoint;
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let url = format!("http://{}", socket.local_addr()?);
        let stop = self.changes.cancellation();
        let prepared = project.prepare(initial, endpoint, stop).await;
        if stop.is_cancelled() {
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
    project: Project,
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
        let active = self.start(prepared).await?;
        if !self.changes.publish(&active, &mut self.routes) {
            return active.shutdown().await;
        }
        let intake = tokio::spawn(accept(connections, server.clone(), self.changes.clone()));
        let result = self.publish_revisions(active).await;
        self.changes.stop();
        server.shutdown();
        let joined = intake.await;
        server.wait_for_shutdown().await;
        result?;
        joined?;
        Ok(())
    }

    async fn start(&self, prepared: PreparedRevision) -> Result<ActiveRevision, Failure> {
        ActiveRevision::start(prepared, self.reports.clone(), self.changes.notification())
            .await
            .map_err(Failure::Startup)
    }

    async fn publish_revisions(&mut self, mut active: ActiveRevision) -> Result<(), Failure> {
        self.events.emit(SessionEvent::Ready {
            app: self.project.name().to_owned(),
            url: self.url.clone(),
        });
        loop {
            let attached = self.changes.endpoint().is_some();
            let replacement = self.replacement().await;
            self.routes.withdraw();
            active.shutdown().await?;
            let Some(next) = replacement else {
                return Ok(());
            };
            if self.changes.cancellation().is_cancelled() {
                return Ok(());
            }
            active = self.start(next).await?;
            if !self.changes.publish(&active, &mut self.routes) {
                return active.shutdown().await;
            }
            let app = self.project.name().to_owned();
            let url = self.url.clone();
            self.events
                .emit(if attached && self.changes.endpoint().is_none() {
                    SessionEvent::DebuggerDetached { app, url }
                } else {
                    SessionEvent::Reloaded { app, url }
                });
        }
    }

    async fn replacement(&mut self) -> Option<PreparedRevision> {
        let mut prepared = None;
        loop {
            let action = self.changes.next(prepared.is_some()).await;
            let Change { build, fallback } = match action {
                Action::Stop => return None,
                Action::Replace => return prepared,
                Action::Prepare(change) => *change,
            };
            let stop = self.changes.cancellation();
            let endpoint = self.changes.endpoint();
            let detaching = endpoint.is_some() && build.options.debug_endpoint.is_none();
            let result = self.project.prepare(build, endpoint, stop).await;
            if stop.is_cancelled() {
                return None;
            }
            match result {
                Ok(next) => {
                    prepared = Some(next);
                    if detaching {
                        self.events.emit(SessionEvent::DebuggerDetachPrepared)
                    }
                }
                Err(error) => {
                    self.changes.failed(fallback, prepared.is_some());
                    let detail = error.to_string();
                    self.events.emit(if detaching {
                        SessionEvent::DebuggerDetachFailed { detail }
                    } else {
                        SessionEvent::ReloadFailed { detail }
                    });
                }
            }
        }
    }
}

async fn accept(connections: IncomingConnections, server: HTTPServer, changes: Arc<Changes>) {
    let mut serving = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            ()=changes.cancellation().cancelled()=>break,
            result=serving.join_next(), if !serving.is_empty()=>{
                if let Some(Err(error))=result{tracing::warn!(%error,"local connection task failed")}
            }
            connection=connections.accept()=>{
                let connection=if changes.endpoint().is_some(){
                    connection.single_request(MatchDeadline::None)
                }else{connection};
                let server=server.clone();
                serving.spawn(async move{
                    if let Err(error)=server.serve(connection).await{
                        tracing::debug!(%error,"local connection closed")
                    }
                });
            }
        }
    }
    server.shutdown();
    while let Some(result) = serving.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error,"local connection failed during shutdown")
        }
    }
}
