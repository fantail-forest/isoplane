mod baseline;

pub use baseline::Baselines;

use std::sync::Arc;

use isoplane_contracts::config::AppManifest;
use {
    isoplane_contracts::identity::Revision,
    isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine},
    isoplane_sandbox::wasm_sandbox::image::ActivationImage,
};

use super::Inputs as Project;

#[derive(Clone)]
enum PreparedActivator {
    Ordinary(Arc<ActivationImage>),
    Debug(Arc<isoplane_execution::execution_engine::DebugTemplate>),
}

/// Validated guest code ready to register with local services.
#[derive(Clone)]
pub struct Prepared {
    activator: PreparedActivator,
    runtime: isoplane_contracts::identity::RuntimeVersion,
    manifest: AppManifest,
    tenant: String,
    version: String,
}

impl Prepared {
    /// Validates and pre-initializes an ordinary local application: its
    /// application package, prepared over the runtime baseline `baselines`
    /// holds.
    pub fn build(
        project: &Project,
        wasm: &[u8],
        configuration: &isoplane_providers::application_secret_source::GuestSettings,
        baselines: &Baselines,
    ) -> Result<Self, super::Error> {
        if project.application_files.files().is_empty() {
            return Err(super::Error::EmptyPackage);
        }
        Self::prepare(project, wasm, configuration, baselines).map_err(super::Error::Preparation)
    }

    fn prepare(
        project: &Project,
        wasm: &[u8],
        configuration: &isoplane_providers::application_secret_source::GuestSettings,
        baselines: &Baselines,
    ) -> anyhow::Result<Self> {
        let mut settings = Vec::new();
        configuration.write_json(&mut settings)?;
        let mut identity = blake3::Hasher::new();
        identity.update(blake3::hash(wasm).as_bytes());
        identity.update(&settings);
        hash_files(&mut identity, &project.application_files);
        let version = identity.finalize().to_hex().to_string();
        let admit = || validate_runtime(project, wasm).map(drop);
        baselines.prepare(project, wasm, &settings, &version, admit)
    }
    /// Validates a marked debug module and compiles it, or reuses its
    /// compilation from the runtime cache, without pre-initialization.
    pub fn build_debug(project: &Project, wasm: &[u8]) -> Result<Self, super::Error> {
        Self::prepare_debug(project, wasm).map_err(super::Error::Preparation)
    }

    fn prepare_debug(project: &Project, wasm: &[u8]) -> anyhow::Result<Self> {
        let manifest = project.manifest.clone();
        let mut identity = blake3::Hasher::new();
        identity.update(blake3::hash(wasm).as_bytes());
        hash_files(&mut identity, &project.application_files);
        let version = identity.finalize().to_hex().to_string();
        let engine = debug_engine(project)?;
        let debug = compile_debug(project, &engine, wasm)?;
        let template = debug.template().clone();
        let compilation = debug.compilation();
        tracing::info!(
            compiled = compilation.compiled(),
            "local debug runtime compilation ready"
        );
        let module = Revision::new(&manifest.name, &version);
        let activator = Arc::new(isoplane_execution::execution_engine::DebugTemplate::new(
            engine, module, template,
        )?);
        Ok(Self {
            activator: PreparedActivator::Debug(activator),
            runtime: project.runtime_profile.clone(),
            manifest,
            tenant: project.tenant(),
            version,
        })
    }
}

/// What preparing a shared runtime ahead of its first session did.
#[repr(C)]
pub struct RuntimePreparation {
    /// Whether the runtime baseline was compiled, rather than found in the cache.
    pub baseline_compiled: bool,
    /// Whether the debug runtime was compiled, rather than found in the cache.
    pub debug_compiled: bool,
}

/// Compiles the shared runtime `wasm` and its debug build `debug_wasm` into
/// `project`'s runtime cache, as the first session and the first debug
/// session of an application package on them would.
pub fn prepare_runtime(
    project: &Project,
    wasm: &[u8],
    debug_wasm: &[u8],
) -> anyhow::Result<RuntimePreparation> {
    let baseline_compiled =
        baseline::prepare_runtime(project, wasm, || validate_runtime(project, wasm).map(drop))?
            .compiled();
    let engine = debug_engine(project)?;
    let debug_compiled = compile_debug(project, &engine, debug_wasm)?
        .compilation()
        .compiled();
    Ok(RuntimePreparation {
        baseline_compiled,
        debug_compiled,
    })
}

/// Hashes a file set by its content, so that a file moving between sets
/// changes the result and a file's time does not.
fn hash_files(hash: &mut blake3::Hasher, files: &isoplane_sandbox::wasm_sandbox::GuestFileSystem) {
    hash_part(hash, &files.content_digest());
}

fn hash_part(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn debug_engine(
    project: &Project,
) -> anyhow::Result<Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>> {
    Ok(Arc::new(isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
        isoplane_sandbox::wasm_sandbox::SandboxProfile {
            pooling: false,
            max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
                project.manifest.memory_max_bytes(),
            ),
            platform_files: project.served_files()?,
            ..Default::default()
        },
    )?))
}

fn engine_configuration(project: &Project) -> isoplane_sandbox::wasm_sandbox::SandboxProfile {
    isoplane_sandbox::wasm_sandbox::SandboxProfile {
        // Each local session owns its engine; a node-sized pool eagerly commits gigabytes on Windows.
        pooling: false,
        max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
            project.manifest.memory_max_bytes(),
        ),
        platform_files: project.platform_files.clone(),
        ..Default::default()
    }
}

struct LocalCompilation {
    cache: isoplane_runtime_build::compilation_cache::CompilationCache,
    lease: Arc<isoplane_runtime_build::compilation_cache::retention::StorageLease>,
}

fn compile_debug(
    project: &Project,
    engine: &Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>,
    wasm: &[u8],
) -> anyhow::Result<isoplane_runtime_build::compilation_cache::CodeLease> {
    use isoplane_runtime_build::runtime_validation::{
        BuildProfile, RuntimeInput, RuntimeValidation,
    };
    use isoplane_sandbox::wasm_sandbox::api::{ModuleInput, ModuleProfile, ModulePurpose};
    let profile = BuildProfile {
        engine: engine.clone(),
        module: ModuleProfile {
            purpose: ModulePurpose::Debug,
            runtime: project.runtime_profile.clone(),
            memory_limit: project.manifest.memory_limit(),
            guest_memory_bytes: project.manifest.guest_memory_bytes,
            limits: project.manifest.validation_limits,
        },
    };
    let input = RuntimeInput(ModuleInput::new(wasm));
    let runtime = RuntimeValidation::for_profile(&profile).validate(input, &profile)?;
    let cache = runtime_cache(project, &runtime.admitted().source().digest().0)?;
    Ok(cache.cache.get_or_compile(&runtime)?)
}

/// Storage for a compiled shared runtime, which holds nothing of the
/// project's and is reused by every project of the user on that runtime.
fn runtime_cache(project: &Project, runtime_identity: &[u8]) -> anyhow::Result<LocalCompilation> {
    let storage = isoplane_runtime_build::compilation_cache::retention::Retention::new(
        project.runtime_cache_directory.clone(),
        isoplane_runtime_build::compilation_cache::retention::RUNTIME_CACHE_BYTES,
    )?;
    local_compilation(project, storage, runtime_identity)
}

fn local_compilation(
    project: &Project,
    storage: isoplane_runtime_build::compilation_cache::retention::Retention,
    artifact_identity: &[u8],
) -> anyhow::Result<LocalCompilation> {
    let mut identity = blake3::Hasher::new();
    identity.update_reader(std::fs::File::open(&project.runtime_library)?)?;
    identity.update(artifact_identity);
    let lease = Arc::new(storage.lease(
        isoplane_runtime_build::compilation_cache::retention::StorageKey(
            *identity.finalize().as_bytes(),
        ),
    )?);
    // SAFETY: only the compiler writes into this private, leased directory.
    let cache = unsafe {
        isoplane_runtime_build::compilation_cache::CompilationCache::from_lease(lease.clone())
    }?;
    Ok(LocalCompilation { cache, lease })
}

fn initialization_network(project: &Project) -> isoplane_prepare::InitializationNetwork {
    let host = ExecutionConfig::default();
    isoplane_prepare::InitializationNetwork {
        tenant: project.tenant(),
        allowlist: project.manifest.bindings.fetch_allowlist.clone(),
        destinations: isoplane_prepare::InitializationDestinations::LocalDevelopment,
        limits: isoplane_sandbox::wasm_sandbox::network::NetworkLimits::default(),
        native_handles: host.guest_resources.native_handles,
        open_connections: project
            .manifest
            .effective_limits()
            .instance_open_connections,
        pending_futures: project
            .manifest
            .effective_limits()
            .pending_futures_per_dispatch,
        buffered_bytes: host.buffered_future_bytes,
    }
}

fn validate_runtime(
    project: &Project,
    wasm: &[u8],
) -> anyhow::Result<isoplane_sandbox::wasm_sandbox::admission::ValidationReport> {
    let report = validate(project, wasm)?;
    if !project.application_files.files().is_empty() {
        anyhow::ensure!(
            report.has_initialize()
                && report
                    .optional_exports
                    .contains(&isoplane_contracts::guest::imports::exports::INITIALIZE_RUNTIME),
            "the installed runtime requires both runtime and application initialization exports"
        );
    }
    Ok(report)
}

fn validate(
    project: &Project,
    wasm: &[u8],
) -> anyhow::Result<isoplane_sandbox::wasm_sandbox::admission::ValidationReport> {
    let manifest = &project.manifest;
    let declaration = project
        .runtime_profile
        .declared_memory_ceiling(manifest.guest_memory_bytes);
    let admission = isoplane_sandbox::wasm_sandbox::admission::ModuleAdmission::portable(
        wasm,
        manifest.memory_limit(),
        declaration,
        &manifest.validation_limits,
    );
    admission.map_err(|violations| {
        anyhow::anyhow!(
            "module rejected:\n{}",
            violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

/// A local application using the shared cell, proxy and persistent host services.
pub struct LocalApp {
    /// Owns guest dispatch and resource cleanup.
    pub cell: Arc<ExecutionEngine>,
    /// Routes local HTTP through the shared request pipeline.
    pub proxy: Arc<isoplane_ingress::HTTPServer>,
    debug: Option<Arc<isoplane_execution::execution_engine::DebugTemplate>>,
}

impl LocalApp {
    /// Stops debugger waits, sockets and guest workers before releasing session state.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        if let Some(debug) = &self.debug {
            debug.stop();
        }
        let status = self.cell.shutdown().await;
        anyhow::ensure!(
            status == isoplane_execution::execution_engine::ShutdownStatus::Stopped,
            "execution cleanup failed"
        );
        Ok(())
    }

    /// Registers ordinary prepared code with local state.
    pub async fn start(
        prepared: Prepared,
        configuration: isoplane_providers::application_secret_source::GuestSettings,
    ) -> Result<Arc<Self>, super::Error> {
        Self::start_with(prepared, configuration)
            .await
            .map_err(super::Error::Startup)
    }

    async fn start_with(
        prepared: Prepared,
        configuration: isoplane_providers::application_secret_source::GuestSettings,
    ) -> anyhow::Result<Arc<Self>> {
        let network = isoplane_sandbox::wasm_sandbox::network::NetworkLimits::default();
        let limits = isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::new(
            isoplane_sandbox::wasm_sandbox::network::ConnectionCeilings {
                in_progress: network.instance_pending_connections,
                open: network.instance_open_connections,
            },
        )?;
        let egress = isoplane_sandbox::wasm_sandbox::network::OutboundConnections::system(limits)?;
        let egress = egress.with_destinations(Arc::new(
            isoplane_sandbox::wasm_sandbox::network::LocalDevelopmentDestinations,
        ));
        let egress = Arc::new(egress);
        let metrics = Arc::new(isoplane_ingress::IngressMetrics::new());
        let cfg = isoplane_ingress::AdmissionLimits::default();
        let services =
            Arc::new(isoplane_execution::execution_engine::ExecutionServices::new(egress.clone()));
        let mut config = ExecutionConfig {
            name: prepared.manifest.name.clone(),
            ..ExecutionConfig::local()
        };
        if matches!(prepared.activator, PreparedActivator::Debug(_)) {
            config.slice_wall_ms_cap = isoplane_execution::execution_engine::DEBUG_BUDGET_MS;
        }
        let capacity = Arc::new(super::capacity::ProjectCapacity::new(&config));
        let (reports, mut events) =
            tokio::sync::mpsc::channel::<isoplane_contracts::observation::ExecutionEvent>(256);
        let reports = Arc::new(reports);
        let images = Arc::new(isoplane_local::artifacts::LocalArtifactStore::session());
        let cell =
            ExecutionEngine::start(config, services, capacity, reports.clone(), images.clone())?;
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        cell.reactor().spawn(async move {
            use isoplane_contracts::observation::ExecutionPhase;
            while let Some(event) = events.recv().await {
                let isoplane_contracts::observation::ExecutionEvent::Work(event) = event else {
                    // HTTP already has a session-local completion span.
                    continue;
                };
                tracing::dispatcher::with_default(&subscriber, || match event.phase {
                    ExecutionPhase::Terminal(measurement) => {
                        tracing::debug!(app=%event.revision.app,
                        work=?measurement.work,outcome=measurement.reason.label(),
                        occupied_ns=measurement.occupied_ns,"development execution settled")
                    }
                    ExecutionPhase::Admission {
                        invocation,
                        decision: Err(cause),
                    } => tracing::debug!(%invocation, %cause,"development request refused"),
                    ExecutionPhase::Admission {
                        decision: Ok(()), ..
                    } => {}
                });
            }
        });
        let debug = match &prepared.activator {
            PreparedActivator::Debug(activator) => Some(activator.clone()),
            PreparedActivator::Ordinary(_) => None,
        };
        let revision = Revision::new(&prepared.manifest.name, &prepared.version);
        let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            &prepared.tenant,
            revision.clone(),
            configuration,
            Vec::new(),
        )?
        .authorize(&prepared.tenant, &revision)?;
        use isoplane_contracts::lifecycle::{
            ApplicationLifecycle, RegistrationSource, SelectionDecision, SettingsDigest,
            TemplateReference, TemplateScope,
        };
        let image: Arc<dyn isoplane_sandbox::wasm_sandbox::image::InstanceSource> =
            match prepared.activator {
                PreparedActivator::Ordinary(activator) => activator,
                PreparedActivator::Debug(activator) => activator,
            };
        let descriptor =
            images.bind_session(isoplane_execution::execution_engine::ServingImage {
                reference: TemplateReference {
                    revision: revision.clone(),
                    runtime: prepared.runtime,
                    scope: TemplateScope::Session,
                    manifest_sha256: {
                        use sha2::Digest;
                        sha2::Sha256::new()
                            .chain_update(prepared.version.as_bytes())
                            .chain_update(serde_json::to_vec(&prepared.manifest)?)
                            .finalize()
                            .into()
                    },
                    settings: SettingsDigest(grant.epoch().0),
                },
                image,
                grant,
                owner: prepared.tenant,
                policy: prepared.manifest,
                tier: isoplane_contracts::identity::CodeTier::Fast,
            })?;
        let mut registration = cell
            .register(
                &revision,
                descriptor.reference.clone(),
                RegistrationSource::Candidate,
            )
            .await?;
        let target = registration.target().clone();
        // A session confirms only its own lifetime. It cannot select a restart deployment.
        cell.reactor().spawn(async move {
            if registration.first_use().await.is_ok() {
                if let Err(error) = registration.confirm(SelectionDecision::Selected) {
                    tracing::error!(%error,"session activation failed");
                }
            }
        });
        let routes = Arc::new(isoplane_local::catalog::LocalApplicationCatalog::project(
            target,
        ));
        let proxy = isoplane_ingress::HTTPServer::new(routes, cell.clone(), metrics, cfg, reports);
        let app = Arc::new(Self { cell, proxy, debug });
        Ok(app)
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    fn project() -> (tempfile::TempDir, Project) {
        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join("runtime");
        std::fs::write(&library, b"runtime").unwrap();
        let project = Project {
            manifest: serde_json::from_str(r#"{"name":"app"}"#).unwrap(),
            state_directory: directory.path().join("state"),
            runtime_library: library,
            compilation_directory: directory.path().join("compiled"),
            runtime_cache_directory: directory.path().join("runtimes"),
            platform_files: Default::default(),
            application_files: Default::default(),
            runtime_profile: isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                sdk_version: "test-sdk".into(),
            },
        };
        (directory, project)
    }

    #[test]
    fn an_active_rebuild_does_not_pin_previous_compilation_entries() {
        let (_directory, project) = project();
        let previous = runtime_cache(&project, b"previous").unwrap();
        let old = previous.lease.directory().to_path_buf();
        std::fs::write(old.join("artifact"), b"compiled").unwrap();
        let current = runtime_cache(&project, b"current").unwrap();
        std::fs::write(current.lease.directory().join("artifact"), b"compiled").unwrap();
        drop(previous);
        isoplane_runtime_build::compilation_cache::retention::Retention::new(
            project.runtime_cache_directory,
            isoplane_runtime_build::compilation_cache::retention::CacheBytes(0),
        )
        .unwrap()
        .prune()
        .unwrap();
        assert!(
            !old.exists(),
            "the active rebuild must not pin an obsolete artifact from the same runtime"
        );
        assert!(
            current.lease.directory().exists(),
            "retention must preserve the current rebuild's storage"
        );
    }

    #[test]
    fn shared_runtime_growth_obeys_local_application_limits_above_the_default() {
        use isoplane_sandbox::wasm_sandbox::{Completion, SliceBudget, StoreBackend, WasmSandbox};
        use {
            isoplane_execution::execution_engine::testing::{InstanceExecution, LivePlatform},
            isoplane_sandbox::wasm_sandbox::platform::ApplicationPolicy,
        };

        for manifest in [
            r#"{"name":"app"}"#,
            r#"{"name":"app","guest_memory_bytes":167772160}"#,
        ] {
            let (_directory, mut project) = project();
            project.manifest = serde_json::from_str(manifest).unwrap();
            project.runtime_profile = isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                sdk_version: "test-sdk".into(),
            };
            let limit = project.manifest.memory_max_bytes();
            let wasm = wat::parse_str(format!(
                r#"(module
                (memory (export "memory") 1 65536)
                (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
                (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 1)
                (func (export "isoplane_initialize") (result i64)
                    (if (i32.ne (memory.grow (i32.const 2048)) (i32.const 1))
                        (then unreachable))
                    (if (i32.ne (memory.grow (i32.const {over_limit_pages})) (i32.const -1))
                        (then unreachable))
                    i64.const 0)
                (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 1))"#,
                over_limit_pages = isoplane_contracts::config::memory_ceiling_bytes(limit)
                    / isoplane_contracts::guest::WASM_PAGE_SIZE as u64
                    - 2048,
            ))
            .unwrap();
            validate(&project, &wasm).unwrap();
            let engine = WasmSandbox::new(isoplane_sandbox::wasm_sandbox::SandboxProfile {
                max_instances: 1,
                pooling: false,
                ..engine_configuration(&project)
            })
            .unwrap();
            let template = engine.load_template(&wasm).unwrap();
            let mut context = InstanceExecution::new(
                isoplane_contracts::identity::InstanceId(1),
                ApplicationPolicy {
                    module: Revision::new("app", "test"),
                    tenant: "test".into(),
                    limits: project.manifest.effective_limits(),
                    allowlist: None,
                },
                Arc::default(),
                None,
            );
            context.platform.limits = project.manifest.effective_limits();
            let mut instance = engine
                .activate(&template, LivePlatform::boxed(Arc::new(context)))
                .unwrap();
            let outcome = instance.run_initialize(SliceBudget::default());
            assert_eq!(outcome.completion, Completion::Done, "{outcome:?}");
            assert_eq!(
                instance.memory().len(),
                2049 * isoplane_contracts::guest::WASM_PAGE_SIZE
            );
            project.runtime_profile = isoplane_contracts::identity::RuntimeVersion::RawWasm;
            assert!(
                validate(&project, &wasm).is_err(),
                "raw modules cannot claim the shared runtime's declaration ceiling"
            );
        }
    }
}
