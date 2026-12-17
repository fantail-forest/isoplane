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
    pub(crate) reclamation: Arc<crate::reclamation::Coordinator>,
    /// The sandbox execution pool.
    pub execution: Arc<crate::execution::NodeCells>,
    retirements: tokio_util::task::TaskTracker,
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
        let store = crate::installed::InstalledApplications::open(&cfg.data_dir)?;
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
        let routes = Arc::new(RoutePublication::with_application_limit(
            cfg.max_applications,
        ));
        let metrics = Arc::new(IngressMetrics::new());
        let proxy = HTTPServer::new(
            routes.catalog(),
            cells.clone(),
            metrics.clone(),
            ingress.requests,
            cells.observer.clone(),
        );
        let admin = Arc::new(crate::execution::CellMetrics::new(cells.clone()));
        let reclamation = crate::reclamation::Coordinator::new(&cells, cfg.host.reclamation);
        let node = Arc::new(Self {
            cfg,
            ingress,
            routes,
            proxy,
            admin,
            metrics,
            background: tokio_util::sync::CancellationToken::new(),
            reclamation,
            execution: cells,
            retirements: tokio_util::task::TaskTracker::new(),
            startup: parking_lot::Mutex::new(Some(startup)),
            control: parking_lot::Mutex::new(Some(control)),
            _daemon: daemon,
        });
        if let Some(cell) = node.execution.cells().first() {
            node.reclamation.start(
                cell.reactor(),
                std::time::Duration::from_millis(node.cfg.host.sweep_interval_ms),
                node.background.clone(),
            );
        }
        Ok(node)
    }

    /// Restores every selected application and pins its recovery files before publishing routes.
    pub async fn restore_installed(&self) -> anyhow::Result<()> {
        let store = crate::installed::InstalledApplications::open(&self.cfg.data_dir)?;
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
        let installed = store.load(&self.cfg.owner, &apps)?;
        let mut routes = Vec::new();
        for (app, selected) in self.cfg.apps.iter().zip(installed) {
            anyhow::ensure!(
                serde_json::to_value(&app.manifest)?
                    == serde_json::to_value(&selected.receipt.manifest)?,
                "application `{}` policy changed; redeploy its bundle before restart",
                app.manifest.name
            );
            routes.push((self.register(selected, false).await?.0, &app.hosts));
        }
        for (route, hosts) in routes {
            self.routes.publish(route, hosts, || {
                Ok::<_, isoplane_local::catalog::RouteError>(())
            })?;
        }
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
        self.routes.clear();
        let execution = self.execution.clone();
        tokio::task::spawn_blocking(move || {
            for engine in execution.cells() {
                engine.shutdown();
            }
        })
        .await?;
        self.retirements.close();
        self.retirements.wait().await;
        let timeout =
            std::time::Duration::from_millis(self.cfg.trace_limits.flush_timeout_ms.get());
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow::anyhow!("observation flush deadline out of range"))?;
        self.execution.observer.flush(deadline).await?;
        Ok(())
    }
}
