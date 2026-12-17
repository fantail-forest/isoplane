//! A locked project has a stable route and a fresh private identity for
//! every attempted build. Only the baseline and verified layers are reusable.
use super::{capacity::ProjectCapacity, Options};
use crate::runtime_cache::{developer_cache, profile};
use anyhow::{ensure, Context};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
    lifecycle::ApplicationLifecycle,
};
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine, ServingImage};
use isoplane_local::{
    artifacts::{LocalArtifactStore, ProjectBaselines},
    catalog::archive::ArchiveLimits,
};
use isoplane_providers::application_secret_source::{GuestSettings, SettingsSnapshot};
use isoplane_runtime_build::{
    baseline::RuntimeBaselines,
    compilation_cache::{CompilationCache, ProjectCompiler},
};
use isoplane_sandbox::wasm_sandbox::{
    api::ModuleInput,
    image::application::{
        ApplicationBase, ApplicationBundle, ApplicationPlan, NetworkAuthority, PreparationNetwork,
    },
    GuestFileSystem,
};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

pub(super) struct Project {
    state: PathBuf,
    name: String,
    owner: String,
    incarnation: u64,
    generation: u64,
    baselines: ProjectBaselines,
}

pub(super) struct Build {
    pub(super) wasm: Vec<u8>,
    pub(super) options: Options,
}

struct Package {
    owner: String,
    policy: AppManifest,
    settings: SettingsSnapshot,
    runtime: RuntimeVersion,
    module: ModuleInput,
    platform: GuestFileSystem,
    files: GuestFileSystem,
    cache: CompilationCache<ProjectCompiler>,
    storage: PathBuf,
}

pub(super) struct PreparedRevision {
    pub(super) generation: u64,
    pub(super) config: ExecutionConfig,
    pub(super) capacity: Arc<ProjectCapacity>,
    pub(super) source: RevisionSource,
}

pub(super) enum RevisionSource {
    Application {
        reader: Arc<LocalArtifactStore>,
        lease: Arc<ServingImage>,
    },
    #[cfg(feature = "local-debug")]
    Debug(Box<crate::debug::DebugSession>),
}

impl Project {
    pub(super) fn new(options: &Options) -> anyhow::Result<Self> {
        use rand::TryRngCore;
        ensure!(
            !options.manifest.name.trim().is_empty(),
            "local application name is empty"
        );
        ensure!(
            options.state_directory.is_absolute(),
            "local state directory must be absolute"
        );
        let identity = blake3::hash(options.state_directory.as_os_str().as_encoded_bytes());
        Ok(Self {
            state: options.state_directory.clone(),
            name: options.manifest.name.clone(),
            owner: format!("local:{identity}"),
            incarnation: rand::rngs::OsRng.try_next_u64()?,
            generation: 0,
            baselines: ProjectBaselines::default(),
        })
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn lock(&self) -> anyhow::Result<fd_lock::RwLock<std::fs::File>> {
        std::fs::create_dir_all(&self.state)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.state.join("dev.lock"))?;
        Ok(fd_lock::RwLock::new(file))
    }

    pub(super) async fn prepare(
        &mut self,
        build: Build,
        endpoint: Option<std::net::SocketAddr>,
        stop: &CancellationToken,
    ) -> anyhow::Result<PreparedRevision> {
        let debug = build.options.debug_endpoint;
        ensure!(
            build.options.state_directory == self.state
                && build.options.manifest.name == self.name
                && (debug.is_none() || debug == endpoint),
            "reload cannot change local session identity or enable a debugger"
        );
        self.generation = self
            .generation
            .checked_add(1)
            .context("project revision limit reached")?;
        let revision = Revision::new(
            &self.name,
            format!("{:016x}-{:016x}", self.incarnation, self.generation),
        );
        let config = ExecutionConfig {
            name: self.name.clone(),
            ..ExecutionConfig::local()
        };
        let capacity = Arc::new(ProjectCapacity::new(&config));
        let owner = self.owner.clone();
        let read = tokio::task::spawn_blocking(move || Package::read(build, owner, revision));
        let package = tokio::select! {
            biased;
            ()=stop.cancelled()=>anyhow::bail!("local session has stopped"),
            result=read=>result??,
        };
        let source = match debug {
            #[cfg(feature = "local-debug")]
            Some(endpoint) => {
                use crate::debug::{DebugRequest, DebugSession};
                RevisionSource::Debug(Box::new(
                    DebugSession::attach(DebugRequest {
                        endpoint,
                        owner: package.owner,
                        policy: package.policy,
                        settings: package.settings,
                        runtime: package.runtime,
                        platform: package.platform,
                        files: package.files,
                        module: package.module,
                        cache: package.cache,
                        stop: stop.clone(),
                    })
                    .await?,
                ))
            }
            #[cfg(not(feature = "local-debug"))]
            Some(_) => anyhow::bail!("the host was built without local debugging support"),
            None => {
                package
                    .prepare(&self.baselines, &config, capacity.clone(), stop)
                    .await?
            }
        };
        Ok(PreparedRevision {
            generation: self.generation,
            config,
            capacity,
            source,
        })
    }
}

impl Package {
    fn read(build: Build, owner: String, revision: Revision) -> anyhow::Result<Self> {
        let options = build.options;
        ensure!(
            options.compilation_directory.is_absolute(),
            "local compiler storage must be absolute"
        );
        ensure!(
            options.runtime_cache_directory.is_absolute(),
            "local runtime cache must be absolute"
        );
        ensure!(
            options.package.is_absolute(),
            "the application package path must be absolute"
        );
        let policy = options.manifest;
        let package = ArchiveLimits::of(&policy)
            .read(&options.package)
            .with_context(|| {
                format!(
                    "serving the application package {}",
                    options.package.display()
                )
            })?;
        ensure!(
            package.runtime.supports_host(),
            "runtime requires host ABI {}",
            package.runtime.requires_host
        );
        ensure!(
            !package.files.files().is_empty(),
            "the application package is empty"
        );
        let runtime = RuntimeVersion::SharedRuntime {
            sdk_version: package.runtime.sdk_version,
        };
        let platform = GuestFileSystem::new(vec![trust_file(options.machine_roots.as_deref())?])?;
        let settings = GuestSettings::from_json(&serde_json::to_vec(&options.configuration)?)?;
        let settings = SettingsSnapshot::freeze(&owner, revision, settings, vec![])?;
        let cache = developer_cache(&options.runtime_cache_directory, &options.runtime_library)?
            .into_compiler();
        Ok(Self {
            owner,
            policy,
            settings,
            runtime,
            platform,
            files: package.files,
            module: ModuleInput::new(&build.wasm),
            cache,
            storage: options.compilation_directory,
        })
    }

    async fn prepare(
        self,
        baselines: &ProjectBaselines,
        host: &ExecutionConfig,
        capacity: Arc<ProjectCapacity>,
        stop: &CancellationToken,
    ) -> anyhow::Result<RevisionSource> {
        let limits = self.policy.effective_limits();
        let network = PreparationNetwork {
            tenant: self.owner.clone(),
            allowlist: self.policy.bindings.fetch_allowlist.clone(),
            destinations: NetworkAuthority::LocalDevelopment,
            limits: Default::default(),
            native_handles: host.guest_resources.native_handles,
            open_connections: limits.instance_open_connections,
            pending_futures: limits.pending_futures_per_dispatch,
            buffered_bytes: host.buffered_future_bytes,
        };
        let bundle = ApplicationBundle::new(
            self.module,
            profile(&self.policy, self.platform),
            self.runtime.clone(),
            &self.policy,
            self.files,
            Some(network),
            Default::default(),
        );
        let baseline = tokio::select! {
            biased;
            ()=stop.cancelled()=>anyhow::bail!("local session has stopped"),
            result=baselines.acquire(&self.cache,bundle.baseline())=>result?,
        };
        let revision = self.settings.revision().clone();
        let plan = ApplicationPlan {
            base: ApplicationBase::Shared(baseline.image),
            bundle,
            storage: self.storage,
        };
        // SAFETY: the CLI chooses private compiler storage outside project
        // content. Only the local producer populates this cache. The reader
        // receives the verified publication and no directory authority.
        let images = tokio::task::spawn_blocking(move || unsafe {
            LocalArtifactStore::project(self.owner, self.policy, self.settings, plan)
        })
        .await??;
        let images = Arc::new(images);
        let producer = ExecutionEngine::producer(capacity, images.clone());
        let result = tokio::select! {
            biased;
            ()=stop.cancelled()=>None,
            result=producer.prepare(&revision,&self.runtime)=>Some(result),
        };
        producer.close().await;
        let prepared = match result.context("local session has stopped")? {
            Ok(report) => report,
            Err(error) => {
                if let Some(detail) = producer.diagnostic(&revision) {
                    return Err(anyhow::Error::new(detail).context(error));
                }
                return Err(error.into());
            }
        };
        ensure!(!stop.is_cancelled(), "local session has stopped");
        let reader = Arc::new(LocalArtifactStore::session());
        let lease = images.handoff(&reader, &prepared.template).await?;
        tracing::info!(
            compiled = baseline.compiled,
            reused = prepared.reused,
            "local preparation over the runtime baseline ready"
        );
        Ok(RevisionSource::Application { reader, lease })
    }
}

/// The trusted roots a guest reads: the machine's exported roots joined to the
/// shipped ones, or the shipped ones alone.
pub(crate) fn trust_file(
    machine_roots: Option<&std::path::Path>,
) -> anyhow::Result<isoplane_sandbox::wasm_sandbox::GuestFile> {
    let trust = match machine_roots {
        Some(path) => {
            let machine = std::fs::read(path).with_context(|| {
                format!("reading the machine's trusted roots {}", path.display())
            })?;
            isoplane_local::trust::GuestTrustStore::local_development(&machine)?
        }
        None => isoplane_local::trust::GuestTrustStore::load(
            &isoplane_local::trust::TrustConfig::default(),
        )?,
    };
    Ok(isoplane_sandbox::wasm_sandbox::GuestFile {
        path: isoplane_local::trust::GUEST_PATH.into(),
        bytes: trust.pem().into(),
        modified_ns: trust.modified_ns(),
    })
}
