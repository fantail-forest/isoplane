//! Session-local reuse of the last verified runtime. Layers never enter
//! this cache, so changing application settings retains the runtime.
use super::{AcquisitionError, BaselineLease, LocalBaselineCache};
use isoplane_runtime_build::{
    baseline::{BaselineBuildError, RuntimeBaselines},
    compilation_cache::{CompilationCache, ProjectCompiler},
};
use isoplane_sandbox::wasm_sandbox::{
    api::CaptureError,
    image::runtime::{BaselineRequest, RuntimeImage},
    WasmSandbox,
};
use std::{path::PathBuf, sync::Arc};

struct Held {
    directory: PathBuf,
    image: RuntimeImage,
}

#[derive(Default, Clone)]
pub struct ProjectBaselines {
    current: Arc<tokio::sync::Mutex<Option<Held>>>,
}

impl RuntimeBaselines for ProjectBaselines {
    async fn acquire(
        &self,
        cache: &CompilationCache<ProjectCompiler>,
        request: BaselineRequest,
    ) -> Result<BaselineLease, BaselineBuildError> {
        use BaselineBuildError::{Initialization, Verification};
        let identity = request
            .source
            .identity()
            .map_err(|error| Verification(CaptureError::Encoding(error)))?;
        let mut current = self.current.lock().await;
        let lease = cache.lease(&super::identity_key(&identity))?;
        if let Some(held) = current
            .as_ref()
            .filter(|held| held.directory == lease.directory() && held.image.identity() == identity)
        {
            return Ok(BaselineLease {
                image: held.image.clone(),
                compiled: false,
            });
        }
        let directory = lease.directory().to_owned();
        let engine = WasmSandbox::new(request.source.engine.clone())
            .map_err(|error| Initialization(CaptureError::Engine(error)))?;
        // SAFETY: only a compiler bound to the developer's trusted root
        // can issue this lease. LocalBaselineCache verifies the mapping.
        let provider = unsafe { LocalBaselineCache::project(Arc::new(engine), lease) };
        let result =
            provider
                .acquire_with_diagnostics(request)
                .await
                .map_err(|error| match error {
                    AcquisitionError::Build(e) => e,
                    AcquisitionError::Read(e) => Verification(CaptureError::Input(e.into())),
                })?;
        if !result.compiled {
            tracing::info!(path=%directory.display(),"reusing the local runtime baseline");
        }
        *current = Some(Held {
            directory,
            image: result.image.clone(),
        });
        Ok(result)
    }
}
