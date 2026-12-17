use crate::{BuildRequest, PrepareError};
use isoplane_sandbox::wasm_sandbox::{
    api::ApplicationSource,
    image::{capture::CaptureOutput, format::PreparedIdentity, runtime::RuntimeImage},
    TemplateImage,
};

/// An application layer and its isolated, verified restore.
pub struct PreparedApplication {
    pub product: CaptureOutput,
    pub template: TemplateImage,
}

impl BuildRequest {
    /// Run the private application stage over an already initialized baseline.
    pub fn over(
        &self,
        baseline: &RuntimeImage,
        storage: &std::path::Path,
    ) -> Result<PreparedApplication, PrepareError> {
        let derived = self
            .baseline()
            .source
            .identity()
            .map_err(PrepareError::Encoding)?;
        if derived != baseline.identity() {
            return Err(PrepareError::Input(anyhow::anyhow!(
                "the runtime baseline was prepared for a different runtime, engine or limits"
            )));
        }
        let identity: PreparedIdentity = self.identity().map_err(PrepareError::Encoding)?;
        crate::initialize::initialize(
            baseline.engine(),
            self,
            ApplicationSource::Baseline(baseline.template().clone()),
            identity,
            storage,
            false,
        )
    }
}

#[cfg(all(target_os = "linux", feature = "rust-guests"))]
pub(crate) fn validate(request: &BuildRequest) -> Result<PreparedIdentity, PrepareError> {
    let ceiling_fits = request.guest_memory_bytes.is_none_or(|limit| {
        isoplane_contracts::config::memory_ceiling_bytes(limit.get())
            <= request.engine.max_memory_bytes
    });
    if !ceiling_fits {
        return Err(PrepareError::Input(anyhow::anyhow!(
            "the guest memory limit's ceiling exceeds the selected worker engine capacity"
        )));
    }
    isoplane_sandbox::wasm_sandbox::admission::ModuleAdmission::portable(
        request.module.wasm(),
        request.memory_limit,
        request
            .runtime
            .declared_memory_ceiling(request.guest_memory_bytes),
        &request.validation_limits,
    )
    .map_err(|violations| {
        PrepareError::Input(anyhow::anyhow!("portable input rejected: {violations:?}"))
    })?;
    request.identity().map_err(PrepareError::Encoding)
}
