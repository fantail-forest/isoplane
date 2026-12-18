//! Admission of one live store. A capacity refusal preserves the original
//! reservation for the instance manager's single bounded retry.
use super::super::store::ServingTemplate;
pub use super::super::store::StoreRequest;
use isoplane_providers::artifact_manager::TemplateLease;
use std::sync::Arc;

pub type ExecutableLease = TemplateLease<Arc<ServingTemplate>>;

/// Safe classifications. Underlying faults stay on the host.
#[derive(Debug, thiserror::Error)]
pub enum ActivationError {
    #[error("invalid executable or activation binding")]
    Corrupt(#[source] anyhow::Error),
    #[error("incompatible executable")]
    Incompatible,
    #[error("restored guest exceeds its application memory limit")]
    MemoryLimit,
    #[error("unable to read the backing image")]
    StorageFault(#[source] anyhow::Error),
    #[error("no sandbox capacity available")]
    Capacity,
}

/// Optional host diagnostics for activation accounting. Keep the original
/// cause and image representation inside the sandbox.
#[derive(Clone, Copy, Debug)]
pub enum ActivationDiagnostic {
    ImageChanged,
    Io {
        kind: std::io::ErrorKind,
        os_error: Option<i32>,
    },
}

impl ActivationError {
    pub fn diagnostic(&self) -> Option<ActivationDiagnostic> {
        let cause = match self {
            Self::StorageFault(cause) | Self::Corrupt(cause) => cause,
            Self::Capacity | Self::MemoryLimit | Self::Incompatible => return None,
        };
        let mut diagnostic = None;
        for source in cause.chain() {
            if let Some(io) = source.downcast_ref::<std::io::Error>() {
                return Some(ActivationDiagnostic::Io {
                    kind: io.kind(),
                    os_error: io.raw_os_error(),
                });
            }
            if source.is::<super::super::image::ReloadedTemplateDiffers>() {
                diagnostic = Some(ActivationDiagnostic::ImageChanged);
            }
        }
        diagnostic
    }

    pub(in crate::wasm_sandbox) fn classify(error: anyhow::Error) -> Self {
        use isoplane_providers::artifact_manager::ArtifactError;
        let error = match error.downcast::<Self>() {
            Ok(typed) => return typed,
            Err(other) => other,
        };
        match error.downcast_ref::<ArtifactError>() {
            Some(ArtifactError::Storage | ArtifactError::Unavailable) => {
                return Self::StorageFault(error)
            }
            Some(ArtifactError::Incompatible) => return Self::Incompatible,
            _ => {}
        }
        if error.is::<wasmtime::PoolConcurrencyLimitError>() {
            return Self::Capacity;
        }
        if error.is::<super::super::BackingFault>()
            || error.chain().any(|cause| cause.is::<std::io::Error>())
        {
            return Self::StorageFault(error);
        }
        Self::Corrupt(error)
    }
}
