//! A build is authorized for a particular sandbox, runtime and admission
//! policy. A caller cannot substitute either the input or the target after
//! validation.
use isoplane_sandbox::wasm_sandbox::{
    AdmissionFault, AdmittedModule, ModuleInput, ModuleProfile, ModulePurpose, WasmSandbox,
};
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

impl ValidatedRuntime {
    pub(crate) fn admitted(&self) -> &AdmittedModule {
        &self.input
    }
    pub(crate) fn engine(&self) -> &Arc<WasmSandbox> {
        &self.engine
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

/// The issuing host picks the approved target. The offline signer can
/// further restrict which runtime and release identity may be built.
pub(crate) struct RuntimeValidation<'a>(&'a BuildProfile);

impl<'a> RuntimeValidation<'a> {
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

    pub(crate) fn for_profile(profile: &'a BuildProfile) -> Self {
        Self(profile)
    }

    pub(crate) fn validate(
        &self,
        input: RuntimeInput,
        profile: &BuildProfile,
    ) -> Result<ValidatedRuntime, ValidationError> {
        if !Arc::ptr_eq(&self.0.engine, &profile.engine)
            || self.0.module != profile.module
            || profile.module.purpose == ModulePurpose::Application
        {
            return Err(ValidationError::UnauthorizedProfile);
        }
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
