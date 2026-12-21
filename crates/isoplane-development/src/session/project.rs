//! A locked project has a stable route and a fresh private identity for
//! every attempted build. Only the baseline and verified layers are reusable.
use super::runtime::{developer_cache, profile};
use super::Failure;
use super::{
    capacity::{ProjectCapacity, ProjectWorkers},
    Options,
};
use isoplane_contracts::{
    config::AppManifest,
    identity::{
        GuestSettings, InvalidSettings, Revision, RuntimeVersion, SettingsError, SettingsSnapshot,
    },
    lifecycle::{ApplicationLifecycle, LifecycleError, PreparationFailure},
};
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine};
use isoplane_local::{
    artifacts::{self, ArtifactError, ProjectBaselines, ProjectPublication},
    catalog::archive::{ArchiveError, ArchiveLimits},
    trust::TrustError,
};
use isoplane_runtime_build::{
    administration::{AdminError, CacheAdministration, HostLibrary},
    baseline::{BaselineBuildError, RuntimeBaselines},
};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBase, ApplicationBundle, ApplicationPlan, CaptureError, GuestFiles, ModuleInput,
    NetworkAuthority, PreparationNetwork,
};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

/// While a build can still be rejected, the current revision stays in service.
#[derive(Debug, thiserror::Error)]
pub(super) enum BuildError {
    #[error("local session has stopped")]
    Stopped,
    #[error("reload cannot change local session identity or enable a debugger")]
    Identity,
    #[error("project revision limit reached")]
    Exhausted,
    #[error("{0}")]
    Input(&'static str),
    #[error("serving the application package {}: {source}", path.display())]
    Archive { path: PathBuf, source: ArchiveError },
    #[error("runtime requires host ABI {0}")]
    HostAbi(String),
    #[error(transparent)]
    Settings(#[from] InvalidSettings),
    #[error(transparent)]
    Snapshot(#[from] SettingsError),
    #[error(transparent)]
    Trust(#[from] TrustError),
    #[error(transparent)]
    Cache(#[from] AdminError),
    #[error(transparent)]
    Baseline(#[from] BaselineBuildError),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Debug(#[from] crate::debug::DebugError),
    #[error(transparent)]
    Preparation(Box<PreparationFailure>),
    #[error("{report}: {source}")]
    Capture {
        report: Box<PreparationFailure>,
        source: Arc<CaptureError>,
    },
}

impl From<PreparationFailure<Option<Arc<CaptureError>>>> for BuildError {
    fn from(mut failure: PreparationFailure<Option<Arc<CaptureError>>>) -> Self {
        if failure.cause == LifecycleError::Stopped {
            return Self::Stopped;
        }
        let diagnostic = failure.diagnostic.take();
        let report = Box::new(failure.into_report());
        match diagnostic {
            Some(source) => Self::Capture { report, source },
            None => Self::Preparation(report),
        }
    }
}

pub(super) struct Project {
    workers: ProjectWorkers,
    state: PathBuf,
    name: String,
    owner: String,
    incarnation: u64,
    generation: u64,
    baselines: ProjectBaselines,
    // The file owns the exclusive lock through worker and callback shutdown.
    _ownership: std::fs::File,
}

pub(super) struct Build {
    // Retain one copy of the native input. Hash it on the preparation
    // worker only after the change queue has selected this build.
    pub(super) wasm: Arc<[u8]>,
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
    pub(super) fn open(options: &Options) -> Result<Self, Failure> {
        use rand::TryRngCore;
        if options.manifest.name.trim().is_empty() {
            return Err(Failure::Project("local application name is empty"));
        }
        if !options.state_directory.is_absolute() {
            return Err(Failure::Project("local state directory must be absolute"));
        }
        let identity = blake3::hash(options.state_directory.as_os_str().as_encoded_bytes());
        let incarnation = rand::rngs::OsRng.try_next_u64()?;
        std::fs::create_dir_all(&options.state_directory)?;
        let ownership = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(options.state_directory.join("dev.lock"))?;
        fs4::FileExt::try_lock(&ownership).map_err(|error| Failure::Busy(error.into()))?;
        Ok(Self {
            state: options.state_directory.clone(),
            workers: ProjectWorkers::available(),
            name: options.manifest.name.clone(),
            owner: format!("local:{identity}"),
            incarnation,
            generation: 0,
            baselines: ProjectBaselines::default(),
            _ownership: ownership,
        })
    }

    pub(super) fn listener_threads(&self) -> usize {
        self.workers.listener()
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) async fn prepare(
        &mut self,
        build: Build,
        endpoint: Option<std::net::SocketAddr>,
        stop: CancellationToken,
    ) -> Result<PreparedRevision, BuildError> {
        let debug = build.options.debug_endpoint;
        if build.options.state_directory != self.state
            || build.options.manifest.name != self.name
            || (debug.is_some() && debug != endpoint)
        {
            return Err(BuildError::Identity);
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(BuildError::Exhausted)?;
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
            ()=stop.cancelled()=>return Err(BuildError::Stopped),
            result=read=>result??,
        };
        let source = match debug {
            #[cfg(feature = "local-debug")]
            Some(endpoint) => {
                let request = package.debug_request(endpoint, stop);
                let session = crate::debug::DebugSession::attach(request).await?;
                RevisionSource::Debug(Box::new(session))
            }
            #[cfg(not(feature = "local-debug"))]
            Some(_) => {
                return Err(BuildError::Input(
                    "the host was built without local debugging support",
                ))
            }
            None => {
                package
                    .prepare(&self.baselines, &config, capacity.clone(), &stop)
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
    fn read(build: Build, owner: String, revision: Revision) -> Result<Self, BuildError> {
        let options = build.options;
        if !options.compilation_directory.is_absolute() {
            return Err(BuildError::Input("local compiler storage must be absolute"));
        }
        if !options.runtime_cache_directory.is_absolute() {
            return Err(BuildError::Input("local runtime cache must be absolute"));
        }
        if !options.package.is_absolute() {
            return Err(BuildError::Input(
                "the application package path must be absolute",
            ));
        }
        let policy = options.manifest;
        let package = ArchiveLimits::of(&policy)
            .read(&options.package)
            .map_err(|source| BuildError::Archive {
                path: options.package,
                source,
            })?;
        if !package.runtime.supports_host() {
            return Err(BuildError::HostAbi(
                package.runtime.requires_host().to_string(),
            ));
        }
        if package.files.is_empty() {
            return Err(BuildError::Input("the application package is empty"));
        }
        let runtime = package.runtime.profile();
        use isoplane_local::trust::{GuestTrustStore, TrustInputs};
        let platform = GuestTrustStore::load(TrustInputs::Development {
            machine_roots: options.machine_roots,
        })?
        .files();
        let settings = GuestSettings::from_values(&options.configuration)?;
        let settings = SettingsSnapshot::freeze(&owner, revision, settings, vec![])?;
        let cache = developer_cache(&options.runtime_cache_directory, &options.runtime_library)?;
        Ok(Self {
            owner,
            policy,
            settings,
            runtime,
            platform,
            files: package.files,
            module: ModuleInput::from(build.wasm),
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
        use crate::debug::DebugRequest;
        DebugRequest {
            endpoint,
            owner: self.owner,
            profile: profile(&self.policy, self.platform),
            policy: self.policy,
            settings: self.settings,
            runtime: self.runtime,
            files: self.files,
            build: Box::new(move |sandbox, profile| {
                self.cache.prepare_debug(self.module, sandbox, profile)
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
    ) -> Result<RevisionSource, BuildError> {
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
            ()=stop.cancelled()=>return Err(BuildError::Stopped),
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
        let producer = ExecutionEngine::producer(
            capacity,
            images.artifacts(),
            Arc::new(NetworkAuthority::system),
            stop,
        );
        let prepared = producer.prepare(&revision, &self.runtime).await?;
        if stop.is_cancelled() {
            return Err(BuildError::Stopped);
        }
        let published = images.handoff(&prepared.template).await?;
        tracing::info!(
            compiled = baseline.compiled,
            reused = prepared.reused,
            "local preparation over the runtime baseline ready"
        );
        Ok(RevisionSource::Application(published))
    }
}
