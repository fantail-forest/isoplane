//! Owned portable input and the policy the sandbox applies before entry.
use crate::wasm_sandbox::{
    admission::{AdmissionError, CaptureExports, Inspection, ValidationReport},
    runtime::StoreRuntime,
    ModuleHash, TemplateImage, WasmSandbox,
};
use isoplane_contracts::{
    config::{GuestMemoryBytes, ValidationLimits},
    identity::RuntimeVersion,
};
use std::sync::{Arc, Weak};

/// Clones share both bytes and identity. A policy check cannot be detached
/// from the byte buffer whose structure it examined.
#[derive(Clone)]
pub struct ModuleInput {
    wasm: Arc<[u8]>,
    digest: ModuleHash,
    #[cfg(feature = "rust-guests")]
    compressed: Arc<std::sync::OnceLock<u64>>,
}

impl ModuleInput {
    pub fn new(wasm: &[u8]) -> Self {
        Self {
            wasm: wasm.into(),
            digest: ModuleHash::of(wasm),
            #[cfg(feature = "rust-guests")]
            compressed: Arc::default(),
        }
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

/// Exact original bytes and the matching, possibly instrumented, code.
pub struct AdmittedModule {
    source: ModuleInput,
    inspection: Inspection,
    instrumented: Option<(Vec<u8>, ModuleHash)>,
    issuer: Weak<StoreRuntime>,
    policy: ModuleProfile,
}

impl AdmittedModule {
    pub(in crate::wasm_sandbox) fn issue(
        engine: &WasmSandbox,
        policy: &ModuleProfile,
        source: ModuleInput,
        inspection: Inspection,
        instrumented: Option<Vec<u8>>,
    ) -> Self {
        Self {
            source,
            inspection,
            instrumented: instrumented.map(|code| {
                let digest = ModuleHash::of(&code);
                (code, digest)
            }),
            issuer: Arc::downgrade(engine.stores()),
            policy: policy.clone(),
        }
    }

    pub(in crate::wasm_sandbox) fn exports_for(
        &self,
        sandbox: &WasmSandbox,
        purpose: ModulePurpose,
    ) -> Option<&CaptureExports> {
        (self.policy.purpose == purpose && self.issuer.ptr_eq(&Arc::downgrade(sandbox.stores())))
            .then_some(&self.inspection.exports)
    }

    pub(in crate::wasm_sandbox) fn matches(
        &self,
        engine: &WasmSandbox,
        input: &ModuleInput,
        policy: &ModuleProfile,
    ) -> bool {
        self.issuer.ptr_eq(&Arc::downgrade(engine.stores()))
            && self.source.digest() == input.digest()
            && &self.policy == policy
    }

    /// Verify the native image against the bytes actually sent to the
    /// compiler. Instrumented runtime bytes differ from the signed input.
    pub(in crate::wasm_sandbox) fn authorizes(
        &self,
        engine: &WasmSandbox,
        code: &TemplateImage,
        purpose: ModulePurpose,
    ) -> Option<&ModuleProfile> {
        self.exports_for(engine, purpose)?;
        (code.is_raw_for(engine) && code.identity() == self.compiler_code().1)
            .then_some(&self.policy)
    }

    pub fn source(&self) -> &ModuleInput {
        &self.source
    }
    pub fn report(&self) -> &ValidationReport {
        &self.inspection.report
    }
    pub(in crate::wasm_sandbox) fn compiler_code(&self) -> (&[u8], ModuleHash) {
        match &self.instrumented {
            Some((bytes, digest)) => (bytes, *digest),
            None => (self.source.wasm(), self.source.digest()),
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn compiler_input(&self) -> &[u8] {
        self.compiler_code().0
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
