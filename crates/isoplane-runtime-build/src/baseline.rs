//! Trusted runtime initialization. This worker has no authority to read
//! an application, sign a release or publish its result.
use crate::{
    compilation_cache::{CacheError, CodeLease, CompilationCache, Compiler, ProjectCompiler},
    runtime_validation::{BuildProfile, RuntimeInput, RuntimeValidation, ValidationError},
};
pub use isoplane_sandbox::wasm_sandbox::image::runtime::BaselineImage;
use isoplane_sandbox::wasm_sandbox::{
    api::{CaptureError, ModulePurpose, RuntimeInitialization},
    image::runtime::{BaselineRequest, RuntimeImage},
    WasmSandbox,
};
use std::{sync::Arc, time::Instant};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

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
        let input = tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(BaselineBuildError::Cancelled);
            }
            worker.reserve(reservation, code, request)
        })
        .await
        .map_err(|err| BaselineBuildError::Initialization(CaptureError::State(err.into())))??;
        input
            .sandbox()
            .clone()
            .initialize_runtime(input)
            .await
            .map_err(BaselineBuildError::capture)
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
        let input = self.reserve(reservation, None, request)?;
        input
            .sandbox()
            .clone()
            .initialize_runtime_blocking(input)
            .map_err(BaselineBuildError::capture)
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

    /// The return value owns the reservation even if the async caller
    /// drops its future while a blocking worker is still compiling.
    fn reserve(
        &self,
        reservation: OwnedSemaphorePermit,
        code: Option<CodeLease>,
        request: BaselineRequest,
    ) -> Result<RuntimeInitialization, BaselineBuildError> {
        let started = Instant::now();
        if request.source.policy.purpose != ModulePurpose::Baseline {
            return Err(ValidationError::UnauthorizedProfile.into());
        }
        let code = match code {
            Some(lease) => lease,
            None => self.compile(&request)?,
        };
        let compiled = code.compilation().compiled();
        code.into_code()
            .bind(
                request,
                reservation,
                self.cache.directory().to_owned(),
                started,
                compiled,
            )
            .map_err(|error| match error {
                CaptureError::InvalidRequest(_) => ValidationError::UnauthorizedProfile.into(),
                _ => BaselineBuildError::capture(error),
            })
    }
}

impl BaselineBuildError {
    fn capture(error: CaptureError) -> Self {
        match error {
            CaptureError::Cancelled => Self::Cancelled,
            CaptureError::Capacity(_) => Self::Capacity,
            CaptureError::Verification(cause) => Self::Verification(*cause),
            error => Self::Initialization(error),
        }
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
