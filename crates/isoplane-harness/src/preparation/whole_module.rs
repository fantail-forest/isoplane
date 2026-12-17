use std::sync::Arc;

use super::{CaptureError, FixturePlan};
use isoplane_sandbox::wasm_sandbox::WasmSandbox;

use super::{load, Prepared};

/// A local preparation provider and the directory holding its compilation cache.
pub struct LocalProvider {
    preparation: FixtureCompiler,
    _cache: tempfile::TempDir,
}

impl std::ops::Deref for LocalProvider {
    type Target = FixtureCompiler;

    fn deref(&self) -> &FixtureCompiler {
        &self.preparation
    }
}

/// A local preparation provider with an empty compilation cache of its own.
pub fn local_preparation() -> LocalProvider {
    let directory = tempfile::tempdir().expect("a compilation cache directory");
    // SAFETY: only the cache's compiler writes into this new, private directory.
    let cache = unsafe {
        isoplane_runtime_build::compilation_cache::CompilationCache::from_trusted_directory(
            directory.path().join("cache"),
        )
    }
    .expect("the compilation cache must open");
    LocalProvider {
        preparation: FixtureCompiler::new(Arc::new(cache)),
        _cache: directory,
    }
}

/// Prepares the module `request` carries, one that carries its whole
/// application as a guest built with the Rust SDK does, the way a node
/// prepares one: its whole initialization as one layer.
pub async fn prepare_whole_module(request: &FixturePlan) -> Result<Prepared, CaptureError> {
    let product = local_preparation()
        .prepare(request, &tokio_util::sync::CancellationToken::new())
        .await?;
    let engine = Arc::new(
        WasmSandbox::new(request.engine.clone()).expect("the request's engine must start"),
    );
    let template = load(
        &engine,
        &product,
        request.identity().expect("the module's identity"),
        None,
    );
    Ok(Prepared {
        template,
        initialized: product.initialized,
        engine,
    })
}

/// Test-owned build authority. All guest calls go through execution.
pub struct FixtureCompiler(Arc<isoplane_runtime_build::compilation_cache::CompilationCache>);

impl FixtureCompiler {
    pub fn new(cache: Arc<isoplane_runtime_build::compilation_cache::CompilationCache>) -> Self {
        Self(cache)
    }

    pub async fn prepare(
        &self,
        request: &FixturePlan,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<isoplane_sandbox::wasm_sandbox::image::capture::CaptureOutput, CaptureError> {
        use isoplane_sandbox::wasm_sandbox::image::application::ApplicationBase;
        if cancel.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        let engine =
            Arc::new(WasmSandbox::new(request.engine.clone()).map_err(CaptureError::Engine)?);
        let admitted = engine
            .admit_module(request.module.clone(), &request.bundle().runtime.policy)
            .map_err(|error| match error {
                isoplane_sandbox::wasm_sandbox::api::AdmissionFault::State(error) => {
                    CaptureError::State(error)
                }
                error => CaptureError::Input(error.into()),
            })?;
        let code = self
            .0
            .load(&engine, admitted.compiler_input())
            .map_err(CaptureError::State)?;
        let base = ApplicationBase::Whole {
            sandbox: engine,
            code: code.template,
            compiled: code.compilation.compiled(),
        };
        Ok(request
            .capture(base, self.0.directory(), cancel.clone())
            .await?
            .into_parts()
            .0)
    }

    pub async fn prepare_runtime_baseline(
        &self,
        request: &isoplane_sandbox::wasm_sandbox::image::runtime::BaselineRequest,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<isoplane_sandbox::wasm_sandbox::image::capture::CaptureOutput, CaptureError> {
        let builder = isoplane_runtime_build::baseline::BaselinePreparation::new(&self.0);
        tokio::select! {
            biased;
            ()=cancel.cancelled()=>Err(CaptureError::Cancelled),
            baseline=builder.build(request.clone())=>Ok(baseline?.product),
        }
    }

    pub async fn prepare_over(
        &self,
        base: &isoplane_sandbox::wasm_sandbox::image::runtime::PublishedBaseline,
        request: &FixturePlan,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<isoplane_sandbox::wasm_sandbox::image::capture::CaptureOutput, CaptureError> {
        use isoplane_sandbox::wasm_sandbox::image::application::ApplicationBase;
        let base = ApplicationBase::Shared(base.load(&request.baseline())?);
        Ok(request
            .capture(base, self.0.directory(), cancel.clone())
            .await?
            .into_parts()
            .0)
    }
}
