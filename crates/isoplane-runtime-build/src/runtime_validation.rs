//! A build is authorized for a particular sandbox, runtime and admission
//! policy. A caller cannot substitute either the input or the target after
//! validation.
use isoplane_sandbox::wasm_sandbox::{
    AdmissionFault, AdmittedModule, CompiledModule, CompilerInput, ModuleInput, ModuleProfile,
    ModulePurpose, RuntimeCode, WasmSandbox,
};
#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::{DebugModule, ModuleHash};
use std::sync::Arc;

/// This compiler targets the active sandbox's native platform. The engine
/// includes its Wasmtime revision, target and enabled features in the
/// compatibility fingerprint.
#[derive(Clone)]
pub struct BuildProfile {
    /// Target sandbox and compiler identity.
    pub engine: Arc<WasmSandbox>,
    /// Intended use and admission limits for this runtime.
    pub module: ModuleProfile,
}

/// Admission and compilation share the same immutable portable bytes.
pub(crate) type RuntimeInput = ModuleInput;

pub(crate) struct ValidatedRuntime {
    input: AdmittedModule,
    engine: Arc<WasmSandbox>,
}

// Keep the issuer and its admission together. The cache can compile the
// exact input and bind the result, but cannot request a different module.
impl ValidatedRuntime {
    pub(crate) fn baseline_input(&self) -> Option<CompilerInput<'_>> {
        self.engine
            .compilation(&self.input, ModulePurpose::Baseline)
    }

    pub(crate) fn bind_baseline(&self, code: CompiledModule) -> Option<RuntimeCode> {
        self.engine.runtime_code(&self.input, code)
    }

    /// Retention keys use the original portable digest. The compiler key
    /// covers the exact bytes after any admission instrumentation.
    #[cfg(feature = "local-debug")]
    pub(crate) fn debug_input(&self) -> Option<(ModuleHash, CompilerInput<'_>)> {
        let input = self.engine.compilation(&self.input, ModulePurpose::Debug)?;
        Some((self.input.source_digest(), input))
    }

    #[cfg(feature = "local-debug")]
    pub(crate) fn bind_debug(self, code: CompiledModule) -> Result<DebugModule, ValidationError> {
        self.engine
            .debug_module(&self.input, code)
            .map_err(|_| ValidationError::UnauthorizedProfile)
    }
}

/// Why the portable runtime was refused before native compilation.
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    /// The caller is not authorized for this target or runtime.
    #[error("runtime profile is not authorized")]
    UnauthorizedProfile,
    /// Portable code failed validation for the target.
    #[error("runtime module is invalid: {0}")]
    InvalidModule(#[source] AdmissionFault),
    /// A required feature is outside the sandbox profile.
    #[error("runtime requires an unsupported feature: {0}")]
    UnsupportedFeature(#[source] AdmissionFault),
    /// The declared memory exceeds the target limit.
    #[error("runtime exceeds the maximum permitted memory: {0}")]
    MemoryCeiling(#[source] AdmissionFault),
}

/// Validation is bound to the host's target. A caller supplies bytes,
/// never a second engine or policy at admission time.
pub(crate) struct RuntimeValidation(BuildProfile);

impl RuntimeValidation {
    /// Reject a mismatched SDK before opening the ordinary or debug cache.
    /// Debug bytes have their own admission after the ordinary baseline.
    #[cfg(feature = "local-debug")]
    pub(crate) fn check_sdk(
        identity: &isoplane_contracts::identity::SdkRuntime,
        source: &isoplane_sandbox::wasm_sandbox::RuntimeSource,
    ) -> Result<(), ValidationError> {
        if source.policy.purpose != ModulePurpose::Baseline
            || source.policy.runtime.shared_runtime_sdk_version() != Some(identity.sdk_version())
            || !identity.supports_host()
            || !identity.matches(source.module.wasm())
        {
            return Err(ValidationError::UnauthorizedProfile);
        }
        Ok(())
    }

    /// A local builder owns its profile. An offline request must instead
    /// match the profile selected independently by the release authority.
    #[cfg(any(test, feature = "offline-publication"))]
    pub(crate) fn for_release(
        approved: BuildProfile,
        requested: &ModuleProfile,
    ) -> Result<Self, ValidationError> {
        if &approved.module != requested || requested.runtime.shared_runtime_sdk_version().is_none()
        {
            return Err(ValidationError::UnauthorizedProfile);
        }
        Self::baseline(approved)
    }

    pub(crate) fn baseline(profile: BuildProfile) -> Result<Self, ValidationError> {
        if profile.module.purpose != ModulePurpose::Baseline {
            return Err(ValidationError::UnauthorizedProfile);
        }
        Ok(Self(profile))
    }

    #[cfg(feature = "local-debug")]
    pub(crate) fn debug(profile: BuildProfile) -> Result<Self, ValidationError> {
        if profile.module.purpose != ModulePurpose::Debug {
            return Err(ValidationError::UnauthorizedProfile);
        }
        Ok(Self(profile))
    }

    pub(crate) fn validate(
        &self,
        input: RuntimeInput,
    ) -> Result<ValidatedRuntime, ValidationError> {
        let profile = &self.0;
        let input = profile
            .engine
            .admit_module(input, &profile.module)
            .map_err(|error| match error {
                AdmissionFault::Denied => ValidationError::UnauthorizedProfile,
                AdmissionFault::Capacity | AdmissionFault::Memory(_) => {
                    ValidationError::MemoryCeiling(error)
                }
                AdmissionFault::Feature(_) => ValidationError::UnsupportedFeature(error),
                _ => ValidationError::InvalidModule(error),
            })?;
        Ok(ValidatedRuntime {
            input,
            engine: profile.engine.clone(),
        })
    }
}

#[cfg(test)]
mod tests;
