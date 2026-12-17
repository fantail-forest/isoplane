mod admin;
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::lifecycle::{ApplicationLifecycle, RevisionRegistration};
use isoplane_local::artifacts::LocalArtifactStore;
#[cfg(any(test, feature = "test-util"))]
use isoplane_local::catalog::DeploymentPin;
use isoplane_local::catalog::DeploymentRecords;

use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::ExecutionServices;
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine};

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
    #[cfg(any(test, feature = "test-util"))]
    engine: Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>,
    pub(crate) execution: Arc<ExecutionEngine>,
    pub(crate) images: Arc<LocalArtifactStore>,
    #[cfg(any(test, feature = "test-util"))]
    owner: String,
}

impl NodeCells {
    /// Builds cells sharing the address policy used by their outbound
    /// transports, serving `trust` to every guest as its root store.
    pub fn build_with_destinations(
        cfg: &crate::config::NodeConfig,
        records: DeploymentRecords,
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
        // SAFETY: the installation is operator-controlled. Its private
        // registry admits only native outputs of this installation's compiler.
        let images = Arc::new(unsafe {
            LocalArtifactStore::installed(&records, &cfg.owner, engine.clone())
        }?);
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

        Ok(Arc::new(Self {
            observer,
            capacity,
            #[cfg(any(test, feature = "test-util"))]
            engine,
            execution,
            images,
            #[cfg(any(test, feature = "test-util"))]
            owner: cfg.owner.clone(),
        }))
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

    /// A fixture has no persistent route table. It still uses the verified
    /// artifact loader and resolves a real first restore before handler entry.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn install_application(
        &self,
        owner: &str,
        installed: DeploymentPin,
    ) -> anyhow::Result<Revision> {
        anyhow::ensure!(owner == self.owner, "deployment belongs to another owner");
        let revision = installed.receipt().revision();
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

    #[cfg(any(test, feature = "test-util"))]
    async fn install(&self, installed: DeploymentPin) -> anyhow::Result<RevisionRegistration> {
        let source = installed.source();
        let image = self.images.load(installed).await?;
        let registration = self
            .execution
            .register(&image.reference.revision, image.reference.clone(), source)
            .await?;
        tracing::info!(revision=%image.reference.revision,"prepared deployment registered");
        Ok(registration)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn sandbox(&self) -> Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox> {
        self.engine.clone()
    }
}

pub(crate) fn initialization_network(
    cfg: &crate::config::NodeConfig,
    manifest: &isoplane_contracts::config::AppManifest,
    allowed_destinations: Vec<std::net::SocketAddr>,
) -> isoplane_sandbox::wasm_sandbox::image::application::PreparationNetwork {
    isoplane_sandbox::wasm_sandbox::image::application::PreparationNetwork {
        tenant: cfg.owner.clone(),
        allowlist: manifest.bindings.fetch_allowlist.clone(),
        destinations:
            isoplane_sandbox::wasm_sandbox::image::application::NetworkAuthority::Public {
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
