//! The operator controls both the runtime inventory and signing pin.
//! Application archives cannot supply either.
use super::{ApplicationPolicy, ConfigurationError, FieldViolation, RuntimeInventory};
use isoplane_contracts::{config::AppManifest, identity::RuntimeVersion};
use isoplane_providers::artifact_manager::{ReleaseAuthority, ReleasePin};
use isoplane_sandbox::wasm_sandbox::{
    ModuleInput, ModuleProfile, ModulePurpose, RuntimeSource, WasmSandbox,
};
use std::collections::HashMap;

/// A required installed release. Missing or invalid output fails both
/// deployment and restart without consulting the local compiler.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRelease {
    /// Immutable installation-wide release name.
    pub name: String,
    /// Exact SDK version listed in the verified local inventory.
    pub sdk_version: String,
    /// Pinned Ed25519 verification key as 64 hexadecimal digits.
    pub public_key: String,
}

impl RuntimeRelease {
    fn decode(&self) -> Result<ReleasePin, &'static str> {
        semver::Version::parse(&self.sdk_version)
            .map_err(|_| "runtime_release requires an exact SDK version")?;
        let mut key = [0u8; 32];
        hex::decode_to_slice(&self.public_key, &mut key)
            .map_err(|_| "runtime_release.public_key requires 64 hexadecimal digits")?;
        ReleasePin::new(&self.name, key).map_err(|_| "runtime_release name or key is invalid")
    }
}

/// Preserve the operator's spelling for print mode. Defer any validation
/// error until the owning application is reached in declaration order.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(from = "RuntimeRelease")]
pub struct ConfiguredRelease {
    #[serde(flatten)]
    input: RuntimeRelease,
    #[serde(skip)]
    pin: Result<ReleasePin, &'static str>,
}

impl From<RuntimeRelease> for ConfiguredRelease {
    fn from(input: RuntimeRelease) -> Self {
        Self {
            pin: input.decode(),
            input,
        }
    }
}

impl ConfiguredRelease {
    pub(super) fn sdk(&self) -> &str {
        &self.input.sdk_version
    }

    pub(super) fn approval(&self) -> Result<&ReleasePin, FieldViolation> {
        self.pin
            .as_ref()
            .map_err(|reason| FieldViolation::Preparation((*reason).into()))
    }

    pub(crate) fn authority(
        &self,
        policy: &AppManifest,
        engine: &WasmSandbox,
        module: ModuleInput,
    ) -> Result<(ReleaseAuthority, RuntimeSource), ConfigurationError> {
        let runtime = RuntimeVersion::SharedRuntime {
            sdk_version: self.sdk().to_owned(),
        };
        let source = RuntimeSource {
            module,
            engine: engine.configuration(),
            policy: ModuleProfile::for_application(runtime, policy, ModulePurpose::Baseline),
        };
        let profile = source
            .baseline_profile(engine)
            .map_err(|_| FieldViolation::Preparation("invalid runtime release profile".into()))?;
        Ok((self.approval()?.clone().bind(profile), source))
    }

    pub(super) fn approve(
        &self,
        inventory: &RuntimeInventory,
        app: &AppManifest,
        engine: &WasmSandbox,
    ) -> Result<(ReleaseAuthority, RuntimeSource), ConfigurationError> {
        let bytes = inventory.module(self.sdk())?;
        self.authority(app, engine, ModuleInput::new(&bytes))
    }
}

impl RuntimeInventory {
    /// Reconstruct each expected release from the current operator policy
    /// before reading any installed artifact, including restart and reload.
    pub(crate) fn policies(
        &self,
        apps: &[ApplicationPolicy],
        engine: &WasmSandbox,
    ) -> Result<HashMap<String, ReleaseAuthority>, ConfigurationError> {
        let mut policies = HashMap::new();
        for app in apps {
            if let Some(pin) = &app.runtime_release {
                let (authority, _) = pin.approve(self, &app.manifest, engine)?;
                policies.insert(app.manifest.name.clone(), authority);
            }
        }
        Ok(policies)
    }
}
