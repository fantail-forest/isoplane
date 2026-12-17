use crate::configuration::{CommandInputs, ServerConfiguration, ValidatedConfiguration};
use crate::ingress_capacity::{IngressCapacityPolicy, ListenerSettings};

use crate::control_channel::{ControlChannel, OperatorSocket, Server};
use isoplane_ingress::{HTTPServer, IngressMetrics};
use isoplane_local::catalog::RoutePublication;
use std::sync::Arc;

/// The shared local host; applications are installed before its listener accepts traffic.
pub struct Node {
    /// Validated operator configuration.
    pub cfg: Arc<CommandInputs>,
    /// Exact Host routing published after installation succeeds.
    pub routes: Arc<RoutePublication>,
    /// Shared HTTP ingress and transport lifecycle.
    pub proxy: Arc<HTTPServer>,
    pub(crate) background: tokio_util::sync::CancellationToken,
    pub(crate) pressure: Arc<crate::memory_pressure::MemoryPressureMonitor>,
    /// The sandbox execution pool.
    pub execution: Arc<crate::execution::NodeCells>,
    ingress: ListenerSettings,
    channel: ControlChannel<Server>,
    control: parking_lot::Mutex<Option<std::os::unix::net::UnixListener>>,
    _socket: OperatorSocket,
    startup: parking_lot::Mutex<Option<isoplane_local::catalog::StartupGuard>>,
}

impl Node {
    /// Assembles real host services without accepting traffic.
    pub fn build(cfg: CommandInputs) -> anyhow::Result<Arc<Self>> {
        let destinations = Arc::new(cfg.egress.clone());
        Self::build_with_destinations(cfg, destinations)
    }

    /// Assembles services with a host-owned destination policy.
    pub fn build_with_destinations(
        cfg: CommandInputs,
        destinations: Arc<dyn isoplane_sandbox::wasm_sandbox::network::DestinationPolicy>,
    ) -> anyhow::Result<Arc<Self>> {
        let verified = ServerConfiguration::validate(cfg)?;
        let ingress = IngressCapacityPolicy::derive(
            &verified,
            rustix::process::getrlimit(rustix::process::Resource::Nofile).current,
        )?;
        Self::assemble(verified, ingress, destinations)
    }

    pub fn assemble(
        verified: ValidatedConfiguration,
        ingress: ListenerSettings,
        destinations: Arc<dyn isoplane_sandbox::wasm_sandbox::network::DestinationPolicy>,
    ) -> anyhow::Result<Arc<Self>> {
        let cfg = verified.shared_inputs();
        let store = isoplane_local::catalog::DeploymentRecords::open(&cfg.data_dir)?;
        let routes = Arc::new(RoutePublication::installed(
            store.clone(),
            &cfg.owner,
            cfg.max_applications,
        ));
        let startup = routes.begin_startup()?;
        let daemon = store.daemon()?;
        let (socket, control) = OperatorSocket::bind(&cfg.data_dir, daemon)?;
        let cells = crate::execution::NodeCells::build_with_destinations(
            &cfg,
            store.clone(),
            destinations,
            verified.profile(),
        )?;
        let channel = ControlChannel::server(
            cfg.clone(),
            store,
            ServerConfiguration::inventory(&verified)?,
            cells.images.clone(),
            cells.execution.clone(),
            routes.clone(),
        );
        let metrics = Arc::new(IngressMetrics::new());
        let proxy = HTTPServer::new(
            routes.catalog(),
            cells.execution.clone(),
            metrics.clone(),
            ingress.requests,
            cells.observer.clone(),
        );
        cells.observer.attach(
            cells.execution.counters(),
            metrics,
            cells.capacity.start_gauge(),
        )?;
        let pressure = crate::memory_pressure::MemoryPressureMonitor::new(
            &cells.execution,
            &cells.capacity,
            cfg.host.reclamation,
        );
        let node = Arc::new(Self {
            cfg,
            ingress,
            routes,
            proxy,
            background: tokio_util::sync::CancellationToken::new(),
            pressure,
            execution: cells,
            startup: parking_lot::Mutex::new(Some(startup)),
            control: parking_lot::Mutex::new(Some(control)),
            _socket: socket,
            channel,
        });
        if let Some(cell) = node.execution.cells().first() {
            node.pressure.start(
                cell.reactor(),
                std::time::Duration::from_millis(node.cfg.host.execution.sweep_interval_ms),
                node.background.clone(),
            );
        }
        Ok(node)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn release_startup_for_fixture(&self) {
        drop(self.startup.lock().take());
    }

    /// Restores every selected application and pins its recovery files before publishing routes.
    pub async fn restore_installed(&self) -> anyhow::Result<()> {
        let mut guard = self
            .startup
            .lock()
            .take()
            .ok_or_else(|| anyhow::anyhow!("startup selection has already been consumed"))?;
        let result = self.channel.reconcile(&mut guard).await;
        *self.startup.lock() = Some(guard);
        result?;
        Ok(())
    }

    /// Serves every application from this process and listener.
    pub async fn serve(self: Arc<Self>, listener: tokio::net::TcpListener) -> anyhow::Result<()> {
        let control = self
            .control
            .lock()
            .take()
            .ok_or_else(|| anyhow::anyhow!("node is already serving"))?;
        let control = tokio::net::UnixListener::from_std(control)?;
        drop(self.startup.lock().take());
        tracing::info!(capacity = %self.ingress, "public HTTP admission");
        tokio::try_join!(
            self.proxy.clone().serve(
                listener,
                self.ingress.listener,
                self.cfg.proxy.body_idle_secs
            ),
            async {
                self.channel
                    .listen(control, &self.background)
                    .await
                    .map_err(anyhow::Error::from)
            }
        )?;
        Ok(())
    }
    pub fn diagnostics(
        &self,
        listener: tokio::net::TcpListener,
    ) -> crate::diagnostics::DiagnosticsServer {
        crate::diagnostics::DiagnosticsServer::new(
            listener,
            &self.cfg.admin,
            &self.cfg.node,
            self.execution.observer.clone(),
        )
    }
    /// Stops admission and cancels active transports.
    pub fn shutdown(&self) {
        self.proxy.shutdown();
        self.execution.capacity.close();
        self.background.cancel();
    }
    /// Joins owned transport cleanup.
    pub async fn wait_for_shutdown(&self) -> anyhow::Result<()> {
        self.proxy.wait_for_shutdown().await;
        self.pressure.join().await;
        self.routes.shutdown().await;
        let stopped = self.execution.execution.shutdown().await;
        let timeout =
            std::time::Duration::from_millis(self.cfg.trace_limits.flush_timeout_ms.get());
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow::anyhow!("observation flush deadline out of range"))?;
        self.execution.observer.flush(deadline).await?;
        anyhow::ensure!(
            stopped == isoplane_execution::execution_engine::ShutdownStatus::Stopped,
            "execution cleanup failed"
        );
        Ok(())
    }
}
