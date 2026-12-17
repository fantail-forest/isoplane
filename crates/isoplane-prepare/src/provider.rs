use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::{BuildRequest, PrepareError};
use isoplane_sandbox::wasm_sandbox::image::{
    capture::CaptureOutput,
    runtime::{BaselineRequest, PublishedBaseline},
};

/// Produces initialized state under supplied sandbox limits.
#[async_trait::async_trait]
pub trait Preparation: Send + Sync {
    /// Initialize the module `request` carries, one that carries its whole
    /// application, and return what it leaves as one layer.
    #[cfg(feature = "rust-guests")]
    async fn prepare(
        &self,
        request: &BuildRequest,
        cancellation: &CancellationToken,
    ) -> Result<CaptureOutput, PrepareError>;

    /// Initialize only the runtime stage of `request`'s module and return it
    /// as the baseline `request` names. Fails with [`PrepareError::Baseline`]
    /// if that stage reads entropy or reaches a capability the sandbox refuses.
    async fn prepare_runtime_baseline(
        &self,
        request: &BaselineRequest,
        cancellation: &CancellationToken,
    ) -> Result<CaptureOutput, PrepareError>;

    /// Initialize `request`'s application over `baseline` and return only
    /// what it changed, as a layer that loads over that baseline. Nothing is
    /// compiled. Fails with [`PrepareError::Engine`] if `request`'s engine
    /// cannot be constructed, and with [`PrepareError::Input`] unless
    /// `baseline` has its recorded digest and is the baseline `request` derives.
    async fn prepare_over(
        &self,
        baseline: &PublishedBaseline,
        request: &BuildRequest,
        cancellation: &CancellationToken,
    ) -> Result<CaptureOutput, PrepareError>;
}

/// Local preparation using the shared sandbox engine and initialization implementation.
/// Guest initialization remains subject to supplied capability and resource limits.
pub struct LocalPreparation {
    pool: Arc<rayon::ThreadPool>,
    cache: Arc<isoplane_runtime_build::compilation_cache::CompilationCache>,
}

impl LocalPreparation {
    /// Create one compilation thread so the preparation CPU report covers its work,
    /// reusing compiler-owned, uninitialized input across deployment configurations.
    pub fn with_cache(
        cache: Arc<isoplane_runtime_build::compilation_cache::CompilationCache>,
    ) -> Result<Self, PrepareError> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .map_err(|error| PrepareError::State(error.into()))?;
        Ok(Self {
            pool: Arc::new(pool),
            cache,
        })
    }

    /// Run `job` on the preparation thread with this provider's cache,
    /// observing `cancellation` before and after it.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        cancellation: &CancellationToken,
        job: impl FnOnce(
                &isoplane_runtime_build::compilation_cache::CompilationCache,
            ) -> Result<T, PrepareError>
            + Send
            + 'static,
    ) -> Result<T, PrepareError> {
        if cancellation.is_cancelled() {
            return Err(PrepareError::Cancelled);
        }
        let pool = self.pool.clone();
        let cache = self.cache.clone();
        let result = tokio::task::spawn_blocking(move || pool.install(|| job(&cache)))
            .await
            .map_err(|error| PrepareError::State(error.into()))??;
        if cancellation.is_cancelled() {
            return Err(PrepareError::Cancelled);
        }
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Preparation for LocalPreparation {
    #[cfg(feature = "rust-guests")]
    async fn prepare(
        &self,
        request: &BuildRequest,
        cancellation: &CancellationToken,
    ) -> Result<CaptureOutput, PrepareError> {
        let request = request.clone();
        self.run(cancellation, move |cache| prepare(&request, cache))
            .await
    }

    async fn prepare_runtime_baseline(
        &self,
        request: &BaselineRequest,
        cancellation: &CancellationToken,
    ) -> Result<CaptureOutput, PrepareError> {
        let builder = isoplane_runtime_build::baseline::BaselinePreparation::new(&self.cache);
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(PrepareError::Cancelled),
            result = builder.build(request.clone()) => Ok(result?.product),
        }
    }

    async fn prepare_over(
        &self,
        baseline: &PublishedBaseline,
        request: &BuildRequest,
        cancellation: &CancellationToken,
    ) -> Result<CaptureOutput, PrepareError> {
        let baseline = baseline.clone();
        let request = request.clone();
        self.run(cancellation, move |cache| {
            let loaded = baseline.load(&request.baseline())?;
            Ok(request.over(&loaded, cache.directory())?.product)
        })
        .await
    }
}

#[cfg(feature = "rust-guests")]
fn prepare(
    request: &BuildRequest,
    cache: &isoplane_runtime_build::compilation_cache::CompilationCache,
) -> Result<CaptureOutput, PrepareError> {
    let identity = crate::product::validate(request)?;
    let wasm = request.module.wasm();
    let engine = isoplane_sandbox::wasm_sandbox::WasmSandbox::new(request.engine.clone())
        .map_err(PrepareError::Engine)?;
    use isoplane_sandbox::wasm_sandbox::{admission::ModuleAdmission, api::ApplicationSource};
    let instrumented = ModuleAdmission::expose_state(wasm).map_err(PrepareError::State)?;
    let loaded = cache
        .load(&engine, &instrumented)
        .map_err(PrepareError::State)?;
    Ok(crate::initialize::initialize(
        &engine,
        request,
        ApplicationSource::Whole(loaded.template),
        identity,
        cache.directory(),
        loaded.compilation.compiled(),
    )?
    .product)
}
