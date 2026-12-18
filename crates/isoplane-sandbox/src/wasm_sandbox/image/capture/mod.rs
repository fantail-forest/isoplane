//! Only a completed private store can supply a capture. Verify the
//! encoded image in a fresh mapping before handing it to a provider.
mod baseline;
pub use baseline::{RuntimeCode, RuntimeInitialization};
pub(crate) mod mutable;
use super::format::{PreparedIdentity, PreparedTemplate};
use crate::wasm_sandbox::{
    api::CaptureError, platform::InitializationPlatform, MappedState, StoreBackend, TemplateImage,
    WasmSandbox,
};
use std::path::Path;

pub(in crate::wasm_sandbox) enum CaptureBasis {
    Runtime,
    Over(TemplateImage),
    #[cfg(feature = "rust-guests")]
    Whole,
}

/// The capture owns the last live mapping and any base lease until
/// reconstruction succeeds. It cannot start a new guest call.
pub(in crate::wasm_sandbox) struct CaptureState {
    template: TemplateImage,
    source: CaptureBasis,
    identity: PreparedIdentity,
    guest: MappedState,
    bindings: InitializationPlatform,
    resources: isoplane_contracts::guest::native_io::PreparedResources,
}

impl CaptureState {
    pub(in crate::wasm_sandbox) fn seal(
        template: TemplateImage,
        source: CaptureBasis,
        identity: PreparedIdentity,
        guest: MappedState,
        bindings: InitializationPlatform,
    ) -> Result<Self, CaptureError> {
        let resources = bindings.resources()?;
        Ok(Self {
            template,
            source,
            identity,
            guest,
            bindings,
            resources,
        })
    }
}

/// Only a fully verified capture reaches this type.
pub struct VerifiedCapture {
    prepared: PreparedTemplate,
    restored: TemplateImage,
    pal_calls: Vec<isoplane_contracts::lifecycle::CapabilityCount>,
    logs: Vec<String>,
}

impl VerifiedCapture {
    /// The image restored and checked while the initializer still owned
    /// the original store.
    pub fn restored(&self) -> &TemplateImage {
        &self.restored
    }
}

impl TemplateImage {
    /// Reconstruct memory and mutable state without executing another stage.
    pub(in crate::wasm_sandbox) fn capture(
        sandbox: &WasmSandbox,
        mut state: CaptureState,
        storage: &Path,
    ) -> Result<VerifiedCapture, CaptureError> {
        let resources = state.resources;
        let guest = &mut state.guest;
        let prepared = match &state.source {
            CaptureBasis::Runtime => {
                sandbox.prepare_runtime_baseline(&state.template, guest, state.identity, resources)
            }
            CaptureBasis::Over(_) => sandbox.prepare_initialized_template_over(
                &state.template,
                guest,
                state.identity,
                resources,
            ),
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole if !state.template.has_initialize() => {
                sandbox.prepare_unchanged(&state.template, state.identity)
            }
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole => sandbox.prepare_initialized_template(
                &state.template,
                guest,
                state.identity,
                resources,
            ),
        }
        .map_err(|e| CaptureError::mapping(e.into()))?;
        let captured = guest
            .capture_mutable_state()
            .map_err(CaptureError::mapping)?;
        let restored = if let CaptureBasis::Over(base) = &state.source {
            sandbox.load_prepared_product_over_in(base, &prepared, storage)
        } else {
            sandbox.load_prepared_product_in(&prepared, storage)
        }
        .map_err(|e| CaptureError::mapping(e.into()))?;
        let mut probe = restored
            .map(
                sandbox,
                super::MapAccess::Initialization(Box::new(state.bindings.probe())),
            )
            .map_err(CaptureError::mapping)?;
        let equal = probe.memory() == guest.memory();
        if guest.backing_failed() || probe.backing_failed() {
            return Err(CaptureError::StorageFault);
        }
        if !equal {
            return Err(CaptureError::RestoreMismatch("memory"));
        }
        let loaded = probe
            .capture_mutable_state()
            .map_err(CaptureError::mapping)?;
        if postcard::to_allocvec(&captured).map_err(CaptureError::Encoding)?
            != postcard::to_allocvec(&loaded).map_err(CaptureError::Encoding)?
        {
            return Err(CaptureError::RestoreMismatch("mutable state"));
        }
        let pal_calls = guest
            .initialization_pal_calls()
            .map_err(CaptureError::mapping)?;
        Ok(VerifiedCapture {
            prepared,
            restored,
            pal_calls,
            logs: state.bindings.logs(),
        })
    }
}

mod output;
pub use output::{CaptureOutput, PreparationStatistics};
