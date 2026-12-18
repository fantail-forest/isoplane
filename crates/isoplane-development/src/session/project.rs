//! A locked project has a stable route and a fresh private identity for
//! every attempted build. Only the baseline and verified layers are reusable.
use super::runtime::{developer_cache, profile};
use super::{
    capacity::{ProjectCapacity, ProjectWorkers},
    Options,
};
use anyhow::{ensure, Context};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
    lifecycle::ApplicationLifecycle,
};
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine};
use isoplane_local::{
    artifacts::{self, ProjectBaselines, ProjectPublication},
    catalog::archive::ArchiveLimits,
};
use isoplane_providers::application_secret_source::{GuestSettings, SettingsSnapshot};
use isoplane_runtime_build::{
    administration::{CacheAdministration, HostLibrary},
    baseline::RuntimeBaselines,
};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBase, ApplicationBundle, ApplicationPlan, GuestFiles, ModuleInput, NetworkAuthority,
    PreparationNetwork,
};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

pub(super) struct Project {
    workers: ProjectWorkers,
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
    platform: GuestFiles,
    files: GuestFiles,
    cache: CacheAdministration<HostLibrary>,
    storage: PathBuf,
}

pub(super) struct PreparedRevision {
    pub(super) generation: u64,
    pub(super) config: ExecutionConfig,
    pub(super) capacity: Arc<ProjectCapacity>,
    pub(super) source: RevisionSource,
}

pub(super) enum RevisionSource {
    Application(ProjectPublication),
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
            workers: ProjectWorkers::available(),
            name: options.manifest.name.clone(),
            owner: format!("local:{identity}"),
            incarnation: rand::rngs::OsRng.try_next_u64()?,
            generation: 0,
            baselines: ProjectBaselines::default(),
        })
    }

    pub(super) fn listener_threads(&self) -> usize {
        self.workers.listener()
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
        let config = self.workers.execution(self.name.clone());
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
                let request = package.debug_request(endpoint, stop.clone());
                let session = crate::debug::DebugSession::attach(request).await?;
                RevisionSource::Debug(Box::new(session))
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
        use isoplane_local::trust::{GuestTrustStore, TrustInputs};
        let platform = GuestTrustStore::load(TrustInputs::Development {
            machine_roots: options.machine_roots,
        })?
        .files();
        let settings = GuestSettings::from_json(&serde_json::to_vec(&options.configuration)?)?;
        let settings = SettingsSnapshot::freeze(&owner, revision, settings, vec![])?;
        let cache = developer_cache(&options.runtime_cache_directory, &options.runtime_library)?;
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

    #[cfg(feature = "local-debug")]
    fn debug_request(
        self,
        endpoint: std::net::SocketAddr,
        stop: CancellationToken,
    ) -> crate::debug::DebugRequest {
        use crate::debug::{DebugError, DebugRequest};
        use isoplane_runtime_build::baseline::BaselineBuildError;
        DebugRequest {
            endpoint,
            owner: self.owner,
            profile: profile(&self.policy, self.platform),
            policy: self.policy,
            settings: self.settings,
            runtime: self.runtime,
            files: self.files,
            build: Box::new(move |sandbox, profile| {
                self.cache
                    .prepare_debug(self.module, sandbox, profile)
                    .map_err(|error| match error {
                        BaselineBuildError::Cancelled => DebugError::Stopped,
                        other => DebugError::Preparation(other.into()),
                    })
            }),
            stop,
        }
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
            result=async {
                let entry = self.cache.baseline(bundle.baseline())?;
                baselines.acquire(entry).await
            }=>result?,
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
            artifacts::project(self.owner, self.policy, self.settings, plan)
        })
        .await??;
        let producer = ExecutionEngine::producer(capacity, images.artifacts());
        let result = tokio::select! {
            biased;
            ()=stop.cancelled()=>None,
            result=producer.prepare(&revision,&self.runtime)=>Some(result),
        };
        producer.close().await;
        let prepared = match result.context("local session has stopped")? {
            Ok(report) => report,
            Err(mut error) => {
                let detail = error.diagnostic.take();
                let report = error.into_report();
                return Err(match detail {
                    Some(cause) => anyhow::Error::new(cause).context(report),
                    None => report.into(),
                });
            }
        };
        ensure!(!stop.is_cancelled(), "local session has stopped");
        let published = images.handoff(&prepared.template).await?;
        tracing::info!(
            compiled = baseline.compiled,
            reused = prepared.reused,
            "local preparation over the runtime baseline ready"
        );
        Ok(RevisionSource::Application(published))
    }
}
