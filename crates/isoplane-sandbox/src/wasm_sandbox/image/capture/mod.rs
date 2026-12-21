//! Only a completed private store can supply a capture. Verify the
//! encoded image in a fresh mapping before handing it to a provider.
use super::format::{ImageReader, LayerKind, PreparedIdentity, PreparedTemplate};
use crate::wasm_sandbox::{
    api::{ActivationError, CaptureError, InitializationRecord},
    image::TemplateImage,
    store::MappedMemory,
    RestoredImage,
};
use isoplane_contracts::lifecycle::CapabilityCount;
use std::path::Path;

pub(in crate::wasm_sandbox) enum CaptureBasis {
    Runtime,
    Over(RestoredImage),
    #[cfg(feature = "rust-guests")]
    Whole,
}

/// The capture owns the last live mapping and any base lease until
/// reconstruction succeeds. It cannot start a new guest call.
pub(in crate::wasm_sandbox) struct CaptureState {
    source: CaptureBasis,
    identity: PreparedIdentity,
    memory: MappedMemory,
    record: InitializationRecord,
}

impl CaptureState {
    pub(in crate::wasm_sandbox) fn seal(
        source: CaptureBasis,
        identity: PreparedIdentity,
        memory: MappedMemory,
        record: InitializationRecord,
    ) -> Self {
        Self {
            source,
            identity,
            memory,
            record,
        }
    }
}

/// Only a fully verified capture reaches this type.
pub struct VerifiedCapture {
    prepared: PreparedTemplate,
    restored: RestoredImage,
    pal_calls: Vec<CapabilityCount>,
    logs: Vec<String>,
}

#[cfg(any(test, feature = "test-util"))]
impl VerifiedCapture {
    /// The image restored and checked while the initializer still owned
    /// the original store.
    pub fn restored(&self) -> &TemplateImage {
        &self.restored.template
    }
}

impl TemplateImage {
    /// Reconstruct memory and mutable state without executing another stage.
    pub(in crate::wasm_sandbox) fn capture(
        mut state: CaptureState,
        reader: ImageReader<'_>,
        storage: &Path,
        probe: impl FnOnce(&TemplateImage, u64) -> Result<MappedMemory, ActivationError>,
    ) -> Result<VerifiedCapture, CaptureError> {
        let resources = state.record.resources;
        let guest = &mut state.memory;
        let target = reader.target();
        let template = guest.template().clone();
        let layer = |kind| template.encode_layer(target, guest, state.identity, resources, kind);
        let (prepared, captured) = match &state.source {
            CaptureBasis::Runtime => layer(LayerKind::RuntimeBaseline),
            CaptureBasis::Over(_) => layer(LayerKind::Over),
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole if !template.has_initialize() => template
                .encode_unchanged(target, state.identity)
                .and_then(|product| {
                    let captured = guest
                        .capture_mutable_state()
                        .map_err(super::format::PreparedError::Engine)?;
                    Ok((product, captured))
                }),
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole => layer(LayerKind::Application),
        }
        .map_err(|e| CaptureError::mapping(e.into()))?;
        let base = match &state.source {
            CaptureBasis::Over(base) => Some(base),
            _ => None,
        };
        let restored = reader
            .product(&prepared, base, storage)
            .map_err(|e| CaptureError::mapping(e.into()))?;
        let mut probe = probe(&restored.template, state.record.memory_limit_bytes)
            .map_err(CaptureError::activation)?;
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
        // Numeric globals retain their exact bit patterns, including NaNs.
        if captured != loaded {
            return Err(CaptureError::RestoreMismatch("mutable state"));
        }
        Ok(VerifiedCapture {
            prepared,
            restored,
            pal_calls: state.record.calls,
            logs: state.record.logs,
        })
    }
}

mod output;
pub use output::{CaptureOutput, PreparationStatistics};
