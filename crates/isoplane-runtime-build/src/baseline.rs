//! Trusted runtime initialization. This worker has no authority to read
//! an application, sign a release or publish its result.
use crate::{
    compilation_cache::{CacheError, CodeLease, CompilationCache, Compiler, ProjectCompiler},
    runtime_validation::{BuildProfile, RuntimeInput, RuntimeValidation, ValidationError},
};
use isoplane_sandbox::wasm_sandbox::{
    api::{
        remaining_budget, CaptureError, InitializationStep, InitializationTurn, ModulePurpose,
        PreparationId, RuntimeInitialization,
    },
    image::{
        capture::CaptureOutput,
        runtime::{BaselineRequest, RuntimeImage},
    },
    WasmSandbox,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

pub type BaselineImage =
    isoplane_providers::artifact_manager::BaselineImage<RuntimeImage, CaptureOutput>;

#[derive(Debug, thiserror::Error)]
pub enum BaselineBuildError {
    #[error("validating runtime: {0}")]
    Validation(#[from] ValidationError),
    #[error("compiling runtime: {0}")]
    Compile(#[from] CacheError),
    #[error("runtime initialization capacity unavailable")]
    Capacity,
    #[error("runtime initialization: {0}")]
    Initialization(#[source] CaptureError),
    #[error("verifying runtime image: {0}")]
    Verification(#[source] CaptureError),
    #[error("runtime build cancelled")]
    Cancelled,
}

/// The compiler scopes a single bounded offline worker. Runtime entry can
/// never park on external IO, so one reservation covers the whole build.
#[derive(Clone)]
pub struct BaselinePreparation<C = Compiler> {
    cache: CompilationCache<C>,
}

impl<C: Clone> BaselinePreparation<C> {
    pub fn new(cache: &CompilationCache<C>) -> Self {
        Self {
            cache: cache.clone(),
        }
    }
}

impl BaselinePreparation {
    /// Validate and compile the chosen runtime if necessary. The native
    /// lease and all private state are retained through verification.
    pub async fn build(
        &self,
        request: BaselineRequest,
    ) -> Result<BaselineImage, BaselineBuildError> {
        self.submit(None, request).await
    }

    /// Offline publication can use an existing authorized native lease.
    pub async fn initialize(
        &self,
        code: &CodeLease,
        request: BaselineRequest,
    ) -> Result<BaselineImage, BaselineBuildError> {
        self.submit(Some(code.clone()), request).await
    }

    async fn submit(
        &self,
        code: Option<CodeLease>,
        request: BaselineRequest,
    ) -> Result<BaselineImage, BaselineBuildError> {
        let reservation = self
            .cache
            .reservations()
            .acquire_owned()
            .await
            .map_err(|_| BaselineBuildError::Capacity)?;
        let cancel = CancellationToken::new();
        let _abandon = cancel.clone().drop_guard();
        let worker = self.clone();
        tokio::task::spawn_blocking(move || worker.run(reservation, code, request, &cancel))
            .await
            .map_err(|err| BaselineBuildError::Initialization(CaptureError::State(err.into())))?
    }

    /// Synchronous SDK build on the caller's own worker. Do not wait for a
    /// compiler already in use on this thread.
    pub fn build_blocking(
        &self,
        request: BaselineRequest,
    ) -> Result<BaselineImage, BaselineBuildError> {
        let reservation = self
            .cache
            .reservations()
            .try_acquire_owned()
            .map_err(|_| BaselineBuildError::Capacity)?;
        self.run(reservation, None, request, &CancellationToken::new())
    }

    fn compile(&self, request: &BaselineRequest) -> Result<CodeLease, BaselineBuildError> {
        let engine = WasmSandbox::new(request.source.engine.clone())
            .map_err(|e| BaselineBuildError::Initialization(CaptureError::Engine(e)))?;
        let profile = BuildProfile {
            engine: Arc::new(engine),
            module: request.source.policy.clone(),
        };
        let validated = RuntimeValidation::for_profile(&profile)
            .validate(RuntimeInput(request.source.module.clone()), &profile)?;
        Ok(self.cache.get_or_compile(&validated)?)
    }

    fn run(
        &self,
        _reservation: OwnedSemaphorePermit,
        code: Option<CodeLease>,
        request: BaselineRequest,
        cancel: &CancellationToken,
    ) -> Result<BaselineImage, BaselineBuildError> {
        use BaselineBuildError::{Cancelled, Initialization, Verification};
        let check = || {
            if cancel.is_cancelled() {
                Err(Cancelled)
            } else {
                Ok(())
            }
        };
        check()?;
        let start = Instant::now();
        if request.source.policy.purpose != ModulePurpose::Baseline {
            return Err(ValidationError::UnauthorizedProfile.into());
        }
        let code = match code {
            Some(lease) => lease,
            None => self.compile(&request)?,
        };
        let engine = &code.profile().engine;
        let source = &request.source;
        if code.source() != source.module.digest()
            || code.profile().module != source.policy
            || source.check_engine(engine).is_err()
        {
            return Err(ValidationError::UnauthorizedProfile.into());
        }
        check()?;
        let identity = source
            .identity()
            .map_err(|e| Initialization(CaptureError::Encoding(e)))?;
        let owner = PreparationId::issue().map_err(Initialization)?;
        let limits = &request.limits;
        remaining_budget(limits, 0, Duration::ZERO).map_err(Initialization)?;
        let input = RuntimeInitialization {
            code: code.template().clone(),
            identity,
            memory_limit: source
                .policy
                .guest_memory_bytes
                .unwrap_or(source.policy.memory_limit)
                .get(),
            log_bytes: limits.log_bytes,
        };
        let begin = Instant::now();
        let mut store = engine
            .initialize_runtime(input, owner)
            .map_err(Initialization)?;
        let mut spent = 0u64;
        loop {
            check()?;
            let budget =
                remaining_budget(limits, spent, begin.elapsed()).map_err(Initialization)?;
            let step = match store.turn().map_err(Initialization)? {
                InitializationTurn::Runtime => InitializationStep::Runtime,
                InitializationTurn::Collect => InitializationStep::Collect,
                InitializationTurn::Complete => break,
                InitializationTurn::Resume => return Err(Initialization(CaptureError::NoWake)),
                InitializationTurn::Application => {
                    return Err(Initialization(CaptureError::InvalidRequest(
                        "application stage in runtime-only preparation",
                    )))
                }
            };
            let report = engine
                .initialize(&mut store, step, budget)
                .map_err(Initialization)?;
            spent = spent.saturating_add(report.occupancy_ns);
        }
        let verified = engine
            .capture(store, self.cache.directory())
            .map_err(Verification)?;
        check()?;
        let (product, template) = verified
            .encode(start, spent, code.compilation().compiled())
            .map_err(Verification)?;
        let baseline =
            RuntimeImage::loaded(engine.clone(), template, &request).map_err(Verification)?;
        Ok(BaselineImage { baseline, product })
    }
}

impl From<BaselineBuildError> for CaptureError {
    fn from(error: BaselineBuildError) -> Self {
        use isoplane_sandbox::wasm_sandbox::api::AdmissionFault;
        match error {
            BaselineBuildError::Initialization(error) | BaselineBuildError::Verification(error) => {
                error
            }
            BaselineBuildError::Validation(ValidationError::InvalidModule(
                AdmissionFault::MissingStage,
            )) => Self::InvalidRequest("a runtime baseline requires both initialization exports"),
            BaselineBuildError::Validation(ValidationError::InvalidModule(
                AdmissionFault::State(error),
            )) => Self::State(error),
            BaselineBuildError::Validation(error) => Self::Input(error.into()),
            BaselineBuildError::Compile(error) => Self::State(error.into()),
            BaselineBuildError::Capacity => {
                Self::Capacity(isoplane_contracts::capacity::CapacityError::Exhausted)
            }
            BaselineBuildError::Cancelled => Self::Cancelled,
        }
    }
}

/// The storage owner decides whether a baseline needs a build. It returns
/// a pinned, verified image for the exact portable input and target profile.
pub trait RuntimeBaselines: Send + Sync {
    fn acquire(
        &self,
        cache: &CompilationCache<ProjectCompiler>,
        request: BaselineRequest,
    ) -> impl std::future::Future<
        Output = Result<
            isoplane_providers::artifact_manager::BaselineLease<RuntimeImage>,
            BaselineBuildError,
        >,
    > + Send;
}

#[cfg(feature = "local-debug")]
mod priming;
#[cfg(feature = "local-debug")]
pub use priming::{DebugCompilation, RuntimePair, RuntimePreparation};
