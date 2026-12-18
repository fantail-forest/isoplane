//! Admission binds the exact source and instrumented bytes to one sandbox.
//! The receipt keeps only its issuer's immutable policy alive.
use super::{CaptureExports, Inspection, ModuleAdmission, ValidationReport};
use crate::wasm_sandbox::{
    api::{ModuleInput, ModuleProfile, ModulePurpose},
    ModuleHash,
};
use std::sync::Arc;

/// Exact original bytes and the matching, possibly instrumented, code.
pub struct AdmittedModule {
    source: ModuleInput,
    inspection: Inspection,
    instrumented: Option<(Vec<u8>, ModuleHash)>,
    issuer: Arc<ModuleAdmission>,
    policy: ModuleProfile,
}

impl AdmittedModule {
    pub(super) fn issue(
        issuer: &Arc<ModuleAdmission>,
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
            issuer: issuer.clone(),
            policy: policy.clone(),
        }
    }

    pub(in crate::wasm_sandbox) fn exports_for(
        &self,
        issuer: &Arc<ModuleAdmission>,
        purpose: ModulePurpose,
    ) -> Option<&CaptureExports> {
        (self.policy.purpose == purpose && Arc::ptr_eq(&self.issuer, issuer))
            .then_some(&self.inspection.exports)
    }

    pub(in crate::wasm_sandbox) fn matches(
        &self,
        issuer: &Arc<ModuleAdmission>,
        input: &ModuleInput,
        policy: &ModuleProfile,
    ) -> bool {
        Arc::ptr_eq(&self.issuer, issuer)
            && self.source.digest() == input.digest()
            && &self.policy == policy
    }

    /// Verify the native image against the bytes actually sent to the
    /// compiler. Instrumented runtime bytes differ from the signed input.
    pub(in crate::wasm_sandbox) fn authorizes(
        &self,
        issuer: &Arc<ModuleAdmission>,
        digest: ModuleHash,
        purpose: ModulePurpose,
    ) -> Option<&ModuleProfile> {
        self.exports_for(issuer, purpose)?;
        (digest == self.compiler_code().1).then_some(&self.policy)
    }

    /// The exact portable input supplied before any instrumentation.
    pub fn source(&self) -> &ModuleInput {
        &self.source
    }

    /// Structural and memory measurements of the final executable module.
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
