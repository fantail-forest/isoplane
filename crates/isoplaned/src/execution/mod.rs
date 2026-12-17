mod admin;
use isoplane_contracts::lifecycle::{ApplicationLifecycle, RevisionRegistration};
use isoplane_local::artifacts::{ExecutableLoader, LocalArtifactStore};
use isoplane_local::catalog::{DeploymentPin, DeploymentRecords};
use isoplane_sandbox::wasm_sandbox::image::InstanceSource;

use std::path::Path;
use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::ExecutionServices;
use {
    isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine},
    isoplane_sandbox::wasm_sandbox::image::ActivationImage,
};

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
    runtimes: Option<crate::package::ApplicationPackageReader>,
    pub(crate) execution: Arc<ExecutionEngine>,
    pub(crate) records: DeploymentRecords,
    images: Arc<LocalArtifactStore<Arc<dyn InstanceSource>>>,
    registry: std::path::PathBuf,
    owner: String,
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
        let records = DeploymentRecords::open(&cfg.data_dir)?;
        let images = Arc::new(LocalArtifactStore::installed(&records));
        let execution = {
            let name = &cfg.host.execution.name;
            let services = ExecutionServices::new(egress.clone());
            #[cfg(feature = "rust-guests")]
            let services = services.with_inline_response_bytes(cfg.network.inline_response_bytes);
            let services = Arc::new(services);
            ExecutionEngine::start(
                ExecutionConfig {
                    name: name.clone(),

                    response_queue_bytes: cfg.response_queue_bytes,
                    ..cfg.host.execution.clone()
                },
                services,
                capacity.clone(),
                observer.clone(),
                images.clone(),
            )?
        };

        if let Some(preparation) = &cfg.preparation {
            preparation.validate()?;
        }
        let runtimes = match cfg.preparation.as_ref().and_then(|p| p.runtimes.as_deref()) {
            Some(directory) => {
                let runtimes = crate::package::ApplicationPackageReader::load(directory)?;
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

        isoplane_runtime_build::compilation_cache::CompilationCache::create_directory(
            &paths.artifacts,
        )?;
        let me = Arc::new(NodeCells {
            observer,
            capacity,
            engine,
            preparation: cfg.preparation.clone(),
            runtimes,
            execution,
            records,
            images,
            registry: paths.registry.clone(),
            owner: cfg.owner.clone(),
            deployer,
        });
        Ok(me)
    }

    pub fn cells(&self) -> &[Arc<ExecutionEngine>] {
        std::slice::from_ref(&self.execution)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn target(
        &self,
        revision: &Revision,
        tier: isoplane_contracts::identity::CodeTier,
    ) -> anyhow::Result<isoplane_contracts::identity::RegistrationTarget> {
        Ok(self.execution.local_target(revision, tier)?)
    }

    pub(crate) async fn restore_for_activation(
        &self,
        installed: DeploymentPin,
    ) -> anyhow::Result<RevisionRegistration> {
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
        self.install(installed).await
    }

    /// A fixture has no persistent route table. It still uses the verified
    /// artifact loader and resolves a real first restore before handler entry.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn install_application(
        &self,
        owner: &str,
        installed: DeploymentPin,
    ) -> anyhow::Result<Revision> {
        anyhow::ensure!(owner == self.owner, "deployment belongs to another owner");
        let revision = installed.receipt.revision();
        let mut registration = self.install(installed).await?;
        anyhow::ensure!(registration.can_decide(), "existing deployment");
        self.execution.reactor().spawn(async move {
            if registration.first_use().await.is_ok() {
                let _ = registration
                    .confirm(isoplane_contracts::lifecycle::SelectionDecision::Selected);
            }
        });
        Ok(revision)
    }

    async fn install(&self, installed: DeploymentPin) -> anyhow::Result<RevisionRegistration> {
        let source = installed.source();
        let deployer = self.deployer.clone();
        let engine = self.engine.clone();
        let image = ExecutableLoader::new(&self.owner, &self.registry)
            .load(&self.images, installed, move |receipt, backing| {
                let template=deployer.restore_prepared(&engine,&receipt).map_err(|error|{
                    tracing::error!(app=%receipt.manifest.name, %error,"prepared image rejected");
                    isoplane_providers::artifact_manager::ArtifactError::Corrupt
                })?;
                let image = ActivationImage::reloading(
                    engine.clone(),
                    template,
                    receipt.revision(),
                    Box::new(move || {
                        let _held = &backing;
                        deployer.restore_prepared(&engine, &receipt)
                    }),
                );
                Ok(Arc::new(image) as Arc<dyn InstanceSource>)
            })
            .await?;
        let registration = self
            .execution
            .register(&image.reference.revision, image.reference.clone(), source)
            .await?;
        tracing::info!(revision=%image.reference.revision,"prepared deployment registered");
        Ok(registration)
    }

    #[cfg(any(test, feature = "test-util"))]
    /// The engine this node's templates are admitted and activated on. A template
    /// prepared in memory can only be installed here when it was built on this engine.
    pub fn engine(&self) -> &isoplane_sandbox::wasm_sandbox::WasmSandbox {
        &self.engine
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
        native_handles: cfg.host.execution.guest_resources.native_handles,
        open_connections: manifest.effective_limits().instance_open_connections,
        pending_futures: manifest.effective_limits().pending_futures_per_dispatch,
        buffered_bytes: cfg.host.execution.buffered_future_bytes,
    }
}

#[cfg(test)]
mod tests;
