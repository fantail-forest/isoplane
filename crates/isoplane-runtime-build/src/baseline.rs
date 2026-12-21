//! Trusted runtime initialization. This worker has no authority to read
//! an application, sign a release or publish its result.
#[cfg(feature = "test-util")]
pub use crate::compilation_cache::ArtifactPaths;
pub use crate::compilation_cache::{CacheError, NativeStorage};
#[cfg(any(feature = "test-util", feature = "rust-guests"))]
pub use crate::compilation_cache::{Compilation, CompilationOutput};
use crate::{
    compilation_cache::retention::StorageLease,
    compilation_cache::{CodeLease, CompilationCache, HostLibrary},
    runtime_validation::{BuildProfile, RuntimeValidation, ValidationError},
};
use isoplane_contracts::capacity::InitializationReservation;
pub use isoplane_sandbox::wasm_sandbox::BaselineImage;
use isoplane_sandbox::wasm_sandbox::{
    BaselineRequest, CaptureError, ModulePurpose, PreparedIdentity, RuntimeImage,
    RuntimeInitialization, WasmSandbox,
};
use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

/// Stage at which a runtime build stopped.
#[derive(Debug, thiserror::Error)]
pub enum BaselineBuildError {
    /// The portable runtime or its requested build profile was refused.
    #[error("validating runtime: {0}")]
    Validation(#[from] ValidationError),
    /// Native compilation or the compiler cache failed.
    #[error("compiling runtime: {0}")]
    Compile(#[from] CacheError),
    /// No initialization slot was available.
    #[error("runtime initialization capacity unavailable")]
    Capacity,
    /// Initialization failed before producing a usable runtime.
    #[error("runtime initialization: {0}")]
    Initialization(#[source] CaptureError),
    /// The runtime image or its identity could not be verified.
    #[error("verifying runtime image: {0}")]
    Verification(#[source] CaptureError),
    /// The build owner requested cancellation.
    #[error("runtime build cancelled")]
    Cancelled,
}

/// The storage scope determines whether the builder can create a native
/// baseline or prime a development cache tied to one host library.
#[derive(Clone)]
pub struct BaselinePreparation<Scope = NativeStorage> {
    cache: CompilationCache<Scope>,
}

impl BaselinePreparation<HostLibrary> {
    #[cfg(feature = "local-debug")]
    pub(crate) fn for_library(cache: CompilationCache<HostLibrary>) -> Self {
        Self { cache }
    }

    /// Bind the requested SDK baseline before the storage provider sees it.
    /// Key derivation stays with the compiler and includes the host library.
    pub(crate) fn entry(
        cache: &CompilationCache<HostLibrary>,
        request: BaselineRequest,
    ) -> Result<BaselineEntry<'_>, BaselineBuildError> {
        if request.source.policy.purpose != ModulePurpose::Baseline {
            return Err(ValidationError::UnauthorizedProfile.into());
        }
        let identity = request
            .source
            .identity()
            .map_err(|error| BaselineBuildError::Verification(CaptureError::Encoding(error)))?;
        Ok(BaselineEntry {
            cache,
            request,
            identity,
        })
    }
}

/// A storage provider can open only this ordinary baseline. Defer the
/// lease until it holds its session lock, so queued reloads pin nothing.
pub struct BaselineEntry<'a> {
    cache: &'a CompilationCache<HostLibrary>,
    identity: PreparedIdentity,
    request: BaselineRequest,
}

impl BaselineEntry<'_> {
    /// Opaque identity of the requested runtime and its preparation profile.
    pub fn identity(&self) -> PreparedIdentity {
        self.identity
    }

    /// Pin the cache entry for this request and build of the host library.
    pub fn lease(&self) -> Result<Arc<StorageLease>, CacheError> {
        self.cache.lease(&self.identity.digest())
    }

    /// Return the bound inputs for the provider to load or prepare.
    pub fn into_request(self) -> BaselineRequest {
        self.request
    }
}

impl BaselinePreparation {
    /// Build baselines using this directory's cache and shared initialization slot.
    pub fn new(storage: &NativeStorage) -> Self {
        Self {
            cache: CompilationCache::native(storage),
        }
    }

    /// Validate and compile the chosen runtime if necessary. The native
    /// lease and all private state are retained through verification.
    pub async fn build(
        &self,
        request: BaselineRequest,
    ) -> Result<BaselineImage, BaselineBuildError> {
        self.submit(None, request).await
    }

    /// Offline publication can use an existing authorized native lease.
    #[cfg(any(test, feature = "offline-publication"))]
    pub(crate) async fn initialize(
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
        let reservation = self.cache.storage().initialization_slot().reserve().await;
        let cancel = CancellationToken::new();
        let _abandon = cancel.clone().drop_guard();
        let worker = self.clone();
        let input = tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(BaselineBuildError::Cancelled);
            }
            worker.bind(reservation, code, request)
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

    /// Synchronous harness build. A fixture may already hold this
    /// compiler's reservation on the calling thread.
    #[cfg(any(test, feature = "test-util"))]
    pub fn build_blocking(
        &self,
        request: BaselineRequest,
    ) -> Result<BaselineImage, BaselineBuildError> {
        let reservation = self
            .cache
            .storage()
            .initialization_slot()
            .try_reserve()
            .map_err(|_| BaselineBuildError::Capacity)?;
        let input = self.bind(reservation, None, request)?;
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
            .validate(request.source.module.clone(), &profile)?;
        Ok(self.cache.get_or_compile(&validated)?)
    }

    /// The return value owns the reservation even if the async caller
    /// drops its future while a blocking worker is still compiling.
    fn bind(
        &self,
        reservation: InitializationReservation,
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
                self.cache.storage().directory().to_owned(),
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

// The fixture API joins runtime and application capture in one result.
// Production callers keep the failing runtime stage.
#[cfg(feature = "test-util")]
impl From<BaselineBuildError> for CaptureError {
    fn from(error: BaselineBuildError) -> Self {
        use isoplane_sandbox::wasm_sandbox::AdmissionFault;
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
    /// Return a verified baseline pinned for the life of the lease. Concurrent callers for
    /// the same entry may reuse the winner.
    fn acquire(
        &self,
        entry: BaselineEntry<'_>,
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
pub use priming::{RuntimePair, RuntimePreparation};
