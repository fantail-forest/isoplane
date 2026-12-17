mod activation;
pub mod deploy;

use crate::admin::NodeAdmin;
use crate::config::NodeConfig;

use isoplane_ingress::{HTTPServer, IngressMetrics};
use isoplane_local::catalog::RoutePublication;
use std::sync::Arc;

/// One measured preparation stage.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeployStage {
    /// Stage name.
    pub name: String,
    /// Observed elapsed milliseconds.
    pub ms: f64,
}

/// The shared local host; applications are installed before its listener accepts traffic.
pub struct Node {
    /// Validated operator configuration.
    pub cfg: NodeConfig,
    /// Exact Host routing published after installation succeeds.
    pub routes: Arc<RoutePublication>,
    /// Shared HTTP ingress and transport lifecycle.
    pub proxy: Arc<HTTPServer>,
    /// Read-only measurements of the local execution pool.
    pub admin: Arc<dyn NodeAdmin>,
    /// Ingress counters and bounded histograms.
    pub metrics: Arc<IngressMetrics>,
    pub(crate) background: tokio_util::sync::CancellationToken,
    pub(crate) pressure: Arc<crate::memory_pressure::MemoryPressureMonitor>,
    /// The sandbox execution pool.
    pub execution: Arc<crate::execution::NodeCells>,
    ingress: crate::config::IngressCapacity,
    startup: parking_lot::Mutex<Option<std::fs::File>>,
    control: parking_lot::Mutex<Option<std::os::unix::net::UnixListener>>,
    _daemon: std::fs::File,
}

impl Node {
    /// Assembles real host services without accepting traffic.
    pub fn build(cfg: NodeConfig) -> anyhow::Result<Arc<Self>> {
        let destinations = Arc::new(cfg.egress.clone());
        Self::build_with_destinations(cfg, destinations)
    }

    /// Assembles services with a host-owned destination policy.
    pub fn build_with_destinations(
        cfg: NodeConfig,
        destinations: Arc<dyn isoplane_sandbox::wasm_sandbox::network::DestinationPolicy>,
    ) -> anyhow::Result<Arc<Self>> {
        cfg.validate()?;
        let ingress = cfg.ingress_capacity(
            rustix::process::getrlimit(rustix::process::Resource::Nofile).current,
        )?;
        let store = isoplane_local::catalog::DeploymentRecords::open(&cfg.data_dir)?;
        let startup = store.deployment()?;
        let daemon = store.daemon()?;
        let control = activation::listen(&cfg.data_dir)?;
        let trust = cfg.trust_bundle()?;
        let cells = crate::execution::NodeCells::build_with_destinations(
            &cfg,
            &crate::execution::NodeStoragePaths::under(&cfg.data_dir),
            destinations,
            &trust,
        )?;
        let routes = Arc::new(RoutePublication::installed(
            cells.records.clone(),
            &cfg.owner,
            cfg.max_applications,
        ));
        let metrics = Arc::new(IngressMetrics::new());
        let proxy = HTTPServer::new(
            routes.catalog(),
            cells.execution.clone(),
            metrics.clone(),
            ingress.requests,
            cells.observer.clone(),
        );
        let admin = Arc::new(crate::execution::CellMetrics::new(cells.clone()));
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
            admin,
            metrics,
            background: tokio_util::sync::CancellationToken::new(),
            pressure,
            execution: cells,
            startup: parking_lot::Mutex::new(Some(startup)),
            control: parking_lot::Mutex::new(Some(control)),
            _daemon: daemon,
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

    /// Restores every selected application and pins its recovery files before publishing routes.
    pub async fn restore_installed(&self) -> anyhow::Result<()> {
        let store = &self.execution.records;
        let _startup = self
            .startup
            .lock()
            .take()
            .ok_or_else(|| anyhow::anyhow!("startup selection has already been consumed"))?;
        let apps: Vec<_> = self
            .cfg
            .apps
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
        let inventory = isoplane_local::catalog::LocalApplicationCatalog::startup(
            store,
            &self.cfg.owner,
            &apps,
        );
        let installed = inventory.selected().await.map_err(|reason| {
            inventory
                .failure()
                .map_or_else(|| anyhow::Error::new(reason), anyhow::Error::new)
        })?;
        let mut routes = Vec::new();
        for (app, selected) in self.cfg.apps.iter().zip(installed) {
            anyhow::ensure!(
                app.manifest == selected.policy,
                "application `{}` policy changed; redeploy its bundle before restart",
                app.manifest.name
            );
            let intent = isoplane_local::catalog::PublicationIntent {
                owner: self.cfg.owner.clone(),
                hosts: app.hosts.clone(),
                receipt: selected.backing.receipt.clone(),
            };
            let registration = self
                .execution
                .restore_for_activation(selected.backing)
                .await?;
            routes.push((intent, registration));
        }
        self.routes.startup(routes)?;
        store.retain_configured(&self.cfg.owner, &apps)?;
        if let Err(error) = store.collect() {
            tracing::warn!(%error, "retired application cleanup failed");
        }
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
            self.clone().serve_activations(control)
        )?;
        Ok(())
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
