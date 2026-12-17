//! Owned portable input and the policy the sandbox applies before entry.
use crate::wasm_sandbox::{
    admission::{AdmissionError, ValidationReport},
    ModuleHash, SandboxRuntime, TemplateImage, WasmSandbox,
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
}

impl ModuleInput {
    pub fn new(wasm: &[u8]) -> Self {
        Self {
            wasm: wasm.into(),
            digest: ModuleHash::of(wasm),
        }
    }
    pub fn wasm(&self) -> &[u8] {
        &self.wasm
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
        }
    }
}

/// Exact original bytes and the matching, possibly instrumented, code.
pub struct AdmittedModule {
    source: ModuleInput,
    report: ValidationReport,
    instrumented: Option<Vec<u8>>,
    issuer: Weak<SandboxRuntime>,
    policy: ModuleProfile,
}

impl AdmittedModule {
    pub(in crate::wasm_sandbox) fn issue(
        engine: &WasmSandbox,
        policy: &ModuleProfile,
        source: ModuleInput,
        report: ValidationReport,
        instrumented: Option<Vec<u8>>,
    ) -> Self {
        Self {
            source,
            report,
            instrumented,
            issuer: Arc::downgrade(&engine.inner),
            policy: policy.clone(),
        }
    }

    /// Verify the native image against the bytes actually sent to the
    /// compiler. Instrumented runtime bytes differ from the signed input.
    pub(in crate::wasm_sandbox) fn authorizes(
        &self,
        engine: &WasmSandbox,
        code: &TemplateImage,
        purpose: ModulePurpose,
    ) -> Option<&ModuleProfile> {
        (self.policy.purpose == purpose
            && self.issuer.ptr_eq(&Arc::downgrade(&engine.inner))
            && code.is_raw_for(engine)
            && code.identity() == ModuleHash::of(self.compiler_input()))
        .then_some(&self.policy)
    }

    pub fn source(&self) -> &ModuleInput {
        &self.source
    }
    pub fn report(&self) -> &ValidationReport {
        &self.report
    }
    pub fn compiler_input(&self) -> &[u8] {
        self.instrumented
            .as_deref()
            .unwrap_or_else(|| self.source.wasm())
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
    #[error("unsupported snapshot state: {0:#}")]
    State(#[source] anyhow::Error),
}
