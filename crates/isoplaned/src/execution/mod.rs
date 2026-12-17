mod admin;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::ExecutionServices;
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine, SandboxTemplate};
use parking_lot::RwLock;

pub use admin::CellMetrics;

/// The read-only files every guest sees, at pre-initialisation and at
/// dispatch alike: today the trust bundle alone.
pub fn platform_files(
    trust: &crate::trust::GuestTrustStore,
) -> Result<
    isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    isoplane_sandbox::wasm_sandbox::FileSystemError,
> {
    isoplane_sandbox::wasm_sandbox::GuestFileSystem::new(vec![
        isoplane_sandbox::wasm_sandbox::GuestFile {
            path: crate::trust::GUEST_PATH.to_string(),
            bytes: trust.pem().into(),
            modified_ns: trust.modified_ns(),
        },
    ])
}

/// The engine sizing from the node's config plus the platform files.
pub fn engine_config(
    cfg: &crate::config::NodeConfig,
    trust: &crate::trust::GuestTrustStore,
) -> Result<
    isoplane_sandbox::wasm_sandbox::SandboxProfile,
    isoplane_sandbox::wasm_sandbox::FileSystemError,
> {
    Ok(isoplane_sandbox::wasm_sandbox::SandboxProfile {
        perf_jitdump: cfg.engine.perf_jitdump,
        max_instances: cfg.engine.max_instances,
        total_tables: cfg.engine.total_tables,
        max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
            cfg.engine.memory_limit_mib << 20,
        ),
        guard_size_bytes: cfg.engine.guard_mib << 20,
        max_core_instance_size_bytes: cfg.engine.max_core_instance_size_bytes,
        table_elements: cfg.engine.table_elements,
        max_tables_per_module: cfg.engine.max_tables_per_module,
        compiler_stack_bytes: cfg.engine.compiler_stack_bytes,
        max_wasm_stack_bytes: cfg.engine.max_wasm_stack_bytes,
        platform_files: platform_files(trust)?,
        ..isoplane_sandbox::wasm_sandbox::SandboxProfile::default()
    })
}

/// The node's cells on one engine, and the cell hosting each registered version.
pub struct NodeCells {
    pub(crate) observer: Arc<crate::observation::LocalExecutionObserver>,
    pub(crate) capacity: Arc<crate::capacity::LocalExecutionCapacity>,
    engine: Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>,
    preparation: Option<crate::preparation::PreparationConfig>,
    /// The shared runtimes application packages are prepared on.
    runtimes: Option<crate::runtimes::Runtimes>,
    cells: Vec<Arc<ExecutionEngine>>,
    owner: String,
    /// Exact deployments registered in this process.
    modules: RwLock<HashSet<Revision>>,
    registration: parking_lot::Mutex<()>,
    /// Controlled local artifact preparation and restoration for this host.
    pub deployer: Arc<crate::deploy::Deployer>,
}

/// What a real node keeps on disk.
pub struct NodeStoragePaths {
    /// The private artifact store populated by this host's compiler.
    pub registry: std::path::PathBuf,
    /// Compiled templates, one `.meta` and `.cwasm` pair per
    /// `(module hash, engine version, micro-architecture)`. Apart from the
    /// registry because these files are mapped and never rewritten.
    pub artifacts: std::path::PathBuf,
}

impl NodeStoragePaths {
    pub fn under(root: &Path) -> Self {
        NodeStoragePaths {
            registry: root.join("registry"),
            artifacts: root.join("artifacts"),
        }
    }
}

impl NodeCells {
    /// Builds cells sharing the address policy used by their outbound
    /// transports, serving `trust` to every guest as its root store.
    pub fn build_with_destinations(
        cfg: &crate::config::NodeConfig,
        paths: &NodeStoragePaths,
        destinations: Arc<dyn isoplane_sandbox::wasm_sandbox::network::DestinationPolicy>,
        trust: &crate::trust::GuestTrustStore,
    ) -> anyhow::Result<Arc<Self>> {
        let egress = Arc::new(
            isoplane_sandbox::wasm_sandbox::network::OutboundConnections::system(
                cfg.connection_limits()?,
            )?
            .with_destinations(destinations),
        );
        let engine = Arc::new(isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
            engine_config(cfg, trust)?,
        )?);

        let capacity = Arc::new(crate::capacity::LocalExecutionCapacity::new(
            crate::capacity::CapacityLimits::server(cfg),
        ));
        let observer = Arc::new(crate::observation::LocalExecutionObserver::new(
            Default::default(),
        )?);
        let mut cells = Vec::with_capacity(1);
        {
            let name = &cfg.host.name;
            let services = ExecutionServices::new(egress.clone());
            #[cfg(feature = "rust-guests")]
            let services = services.with_inline_response_bytes(cfg.network.inline_response_bytes);
            let services = Arc::new(services);
            cells.push(ExecutionEngine::start(
                ExecutionConfig {
                    name: name.clone(),

                    response_queue_bytes: cfg.response_queue_bytes,
                    ..cfg.host.clone()
                },
                services,
                capacity.clone(),
                observer.clone(),
            )?);
        }

        if let Some(preparation) = &cfg.preparation {
            preparation.validate()?;
        }
        let runtimes = match cfg.preparation.as_ref().and_then(|p| p.runtimes.as_deref()) {
            Some(directory) => {
                let runtimes = crate::runtimes::Runtimes::load(directory)?;
                tracing::info!(
                    directory = %directory.display(),
                    sdk_versions = ?runtimes.sdk_versions().collect::<Vec<_>>(),
                    "installed shared runtimes checked"
                );
                Some(runtimes)
            }
            None => None,
        };
        let deployer = Arc::new(crate::deploy::Deployer::open(&paths.registry)?);
        tracing::info!(
            registry = %paths.registry.display(),
            "deploy pipeline ready (validate -> pre-init -> compile -> publish -> register)"
        );

        isoplane_sandbox::wasm_sandbox::CompilationCache::create_directory(&paths.artifacts)?;
        let me = Arc::new(NodeCells {
            observer,
            capacity,
            engine,
            preparation: cfg.preparation.clone(),
            runtimes,
            cells,
            owner: cfg.owner.clone(),
            modules: RwLock::new(HashSet::new()),
            registration: parking_lot::Mutex::new(()),
            deployer,
        });
        Ok(me)
    }

    pub fn cells(&self) -> &[Arc<ExecutionEngine>] {
        &self.cells
    }

    /// Return a publication target belonging to this engine's exact registration.
    pub fn target(
        &self,
        revision: &Revision,
        tier: isoplane_contracts::identity::CodeTier,
    ) -> anyhow::Result<isoplane_contracts::identity::LocalTarget> {
        Ok(self
            .cell_for(&revision.app, &revision.version)?
            .local_target(revision, tier)?)
    }

    fn cell_for(&self, app: &str, version: &str) -> anyhow::Result<Arc<ExecutionEngine>> {
        let module = Revision::new(app, version);
        anyhow::ensure!(
            self.modules.read().contains(&module),
            "deployment `{module}` is not registered on this host"
        );
        self.cells
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("host execution pool is absent"))
    }

    pub(crate) fn retire(&self, module: &Revision) {
        let _registration = self.registration.lock();
        if self.modules.write().remove(module) {
            for cell in &self.cells {
                cell.retire_module(module);
            }
        }
    }

    /// Restore a locally selected application without compilation or initialization.
    pub async fn restore_application(
        &self,
        tenant: &str,
        installed: crate::installed::InstalledApplication,
    ) -> anyhow::Result<Revision> {
        self.restore_for_activation(tenant, installed, None).await
    }

    pub(crate) async fn restore_for_activation(
        &self,
        tenant: &str,
        installed: crate::installed::InstalledApplication,
        first: Option<isoplane_execution::execution_engine::ActivationDecision>,
    ) -> anyhow::Result<Revision> {
        let receipt = &installed.receipt;
        self.preparation.as_ref().ok_or_else(|| {
            anyhow::anyhow!("restoration requires installed runtime configuration")
        })?;
        let sdk_version = receipt
            .runtime_profile
            .shared_runtime_sdk_version()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "installed deployments must be prepared from an application package on an installed shared runtime"
                )
            })?;
        anyhow::ensure!(
            self.runtimes
                .as_ref()
                .is_some_and(|runtimes| runtimes.supports(sdk_version)),
            "installed deployment {} was prepared on SDK {sdk_version}'s runtime, which this node does not install",
            receipt.version
        );
        self.install(tenant, installed, first).await
    }

    /// Loads a newly prepared publication, retaining its backing lease in the activator.
    pub async fn install_application(
        &self,
        owner: &str,
        installed: crate::installed::InstalledApplication,
    ) -> anyhow::Result<Revision> {
        self.install(owner, installed, None).await
    }

    async fn install(
        &self,
        owner: &str,
        installed: crate::installed::InstalledApplication,
        first: Option<isoplane_execution::execution_engine::ActivationDecision>,
    ) -> anyhow::Result<Revision> {
        let (receipt, lease) = installed.into_parts();
        anyhow::ensure!(owner == self.owner, "deployment belongs to another owner");
        let template = self.deployer.restore_prepared(&self.engine, &receipt)?;
        let module = Revision::new(&receipt.manifest.name, &receipt.version);
        let manifest = receipt.manifest.clone();
        let tenant = owner;
        let settings = self.deployer.runtime_settings(tenant, &receipt).await?;
        let _registration = self.registration.lock();
        anyhow::ensure!(
            !self.modules.read().contains(&module),
            "application `{}` already has deployment `{}`",
            module.app,
            module.version
        );
        anyhow::ensure!(
            !tenant.trim().is_empty() && manifest.name == module.app,
            "module registration requires the established application and owner"
        );
        let cell = self
            .cells
            .first()
            .ok_or_else(|| anyhow::anyhow!("host execution pool is absent"))?;
        anyhow::ensure!(
            receipt.manifest.name == module.app && receipt.version == module.version,
            "prepared settings receipt does not match the registered application version"
        );
        let deployer = self.deployer.clone();
        let engine = self.engine.clone();
        let activator = SandboxTemplate::reloading(
            self.engine.clone(),
            template,
            module.clone(),
            Box::new(move || {
                let _held = &lease;
                deployer.restore_prepared(&engine, &receipt)
            }),
        );
        let activator = match first {
            Some(callback) => activator.on_first_activation(callback),
            None => activator,
        };
        let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            tenant,
            module.clone(),
            settings.configuration,
            settings.allowed_destinations,
        )?
        .authorize(tenant, &module)?;
        cell.register_with_grant(tenant, Arc::new(activator), manifest, grant)?;
        self.modules.write().insert(module.clone());
        tracing::info!(app = %module.app, version = %module.version, cell = %cell.cfg.name, "prepared module registered");
        Ok(module)
    }

    #[cfg(any(test, feature = "test-util"))]
    /// The engine this node's templates are admitted and activated on. A template
    /// prepared in memory can only be installed here when it was built on this engine.
    pub fn engine(&self) -> &isoplane_sandbox::wasm_sandbox::WasmSandbox {
        &self.engine
    }
}

/// Exact registered deployment dispatch through the shared execution pool.
#[async_trait::async_trait]
impl InvocationDispatcher for NodeCells {
    async fn dispatch(
        &self,
        target: isoplane_contracts::identity::InvocationTarget,
        work: isoplane_contracts::dispatch::Invocation,
        deadline: isoplane_contracts::dispatch::MatchDeadline,
        cancel: isoplane_contracts::dispatch::Cancellation,
    ) -> Result<isoplane_contracts::dispatch::Accepted, isoplane_contracts::dispatch::Refusal> {
        let engine = self
            .cell_for(target.app(), target.version())
            .map_err(|_| isoplane_contracts::dispatch::Refusal::StaleTarget)?;
        InvocationDispatcher::dispatch(engine.as_ref(), target, work, deadline, cancel).await
    }
}

pub(crate) fn initialization_network(
    cfg: &crate::config::NodeConfig,
    manifest: &isoplane_contracts::config::AppManifest,
    allowed_destinations: Vec<std::net::SocketAddr>,
) -> isoplane_prepare::InitializationNetwork {
    isoplane_prepare::InitializationNetwork {
        tenant: cfg.owner.clone(),
        allowlist: manifest.bindings.fetch_allowlist.clone(),
        destinations: isoplane_prepare::InitializationDestinations::Public {
            baseline: cfg.egress.clone(),
            exceptions: allowed_destinations,
        },
        limits: cfg.network,
        native_handles: cfg.host.guest_resources.native_handles,
        open_connections: manifest.effective_limits().instance_open_connections,
        pending_futures: manifest.effective_limits().pending_futures_per_dispatch,
        buffered_bytes: cfg.host.buffered_future_bytes,
    }
}

#[cfg(test)]
mod tests;
