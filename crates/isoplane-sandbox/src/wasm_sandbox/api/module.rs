//! Owned portable input and the policy the sandbox applies before entry.
use crate::wasm_sandbox::{admission::AdmissionError, ModuleHash};
use isoplane_contracts::{
    config::{GuestMemoryBytes, ValidationLimits},
    identity::RuntimeVersion,
};
use std::sync::Arc;

/// Clones share both bytes and identity. A policy check cannot be detached
/// from the byte buffer whose structure it examined.
#[derive(Clone)]
pub struct ModuleInput {
    wasm: Arc<[u8]>,
    digest: ModuleHash,
    #[cfg(feature = "rust-guests")]
    compressed: Arc<std::sync::OnceLock<u64>>,
}

impl From<Arc<[u8]>> for ModuleInput {
    fn from(wasm: Arc<[u8]>) -> Self {
        Self {
            digest: ModuleHash::of(&wasm),
            wasm,
            #[cfg(feature = "rust-guests")]
            compressed: Arc::default(),
        }
    }
}

impl ModuleInput {
    pub fn new(wasm: &[u8]) -> Self {
        Self::from(Arc::<[u8]>::from(wasm))
    }
    pub fn wasm(&self) -> &[u8] {
        &self.wasm
    }
    /// Only the measurement belongs to the immutable bytes. Every
    /// admission compares it with that deployment's own ceiling.
    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn compressed_size(&self) -> Result<u64, std::io::Error> {
        if let Some(size) = self.compressed.get() {
            return Ok(*size);
        }
        let size = zstd::encode_all(self.wasm(), 19)?.len() as u64;
        let _ = self.compressed.set(size);
        Ok(size)
    }
    pub fn digest(&self) -> ModuleHash {
        self.digest
    }
}

/// A debugger module is never instrumented for snapshotting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModulePurpose {
    /// A baseline must provide both the runtime and application stages.
    Baseline,
    /// An application can supply a self-contained module when enabled.
    Application,
    #[cfg(feature = "local-debug")]
    Debug,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleProfile {
    pub runtime: RuntimeVersion,
    pub purpose: ModulePurpose,
    pub memory_limit: GuestMemoryBytes,
    pub guest_memory_bytes: Option<GuestMemoryBytes>,
    pub limits: ValidationLimits,
    /// Operator override for a self-contained application. Shared code
    /// and package files have separate admission budgets.
    pub module_bytes_compressed: Option<u64>,
}

impl ModuleProfile {
    /// The initializer sees the guest ceiling when set, or the declared
    /// module memory limit otherwise.
    pub(in crate::wasm_sandbox) fn initialization_memory(&self) -> u64 {
        self.guest_memory_bytes.unwrap_or(self.memory_limit).get()
    }

    /// Bind a portable module to the same per-application ceilings for
    /// publication, preparation and subsequent deployment.
    pub fn for_application(
        runtime: RuntimeVersion,
        policy: &isoplane_contracts::config::AppManifest,
        purpose: ModulePurpose,
    ) -> Self {
        Self {
            runtime,
            purpose,
            memory_limit: policy.memory_limit(),
            guest_memory_bytes: policy.guest_memory_bytes,
            limits: policy.validation_limits,
            #[cfg(feature = "rust-guests")]
            module_bytes_compressed: policy.resource_limits.module_bytes_compressed,
            #[cfg(not(feature = "rust-guests"))]
            module_bytes_compressed: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AdmissionFault {
    #[error("module is not permitted for this mode")]
    Denied,
    #[error("invalid portable module: {0}")]
    InvalidModule(#[source] AdmissionError),
    #[error("unsupported engine feature: {0}")]
    Feature(#[source] AdmissionError),
    #[error("invalid guest interface: {0}")]
    Signature(#[source] AdmissionError),
    #[error("invalid module structure: {0}")]
    Structure(#[source] AdmissionError),
    #[error("memory limits rejected: {0}")]
    Memory(#[source] AdmissionError),
    #[error("the guest memory limit's ceiling exceeds the selected worker engine capacity")]
    Capacity,
    #[error("the installed runtime requires both runtime and application initialization exports")]
    MissingStage,
    #[error("compressed module size rejected: {0}")]
    Size(#[source] AdmissionError),
    #[error("unsupported snapshot state: {0:#}")]
    State(#[source] anyhow::Error),
}
