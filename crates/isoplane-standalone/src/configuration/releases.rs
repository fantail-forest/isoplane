//! The operator controls both the runtime inventory and signing pin.
//! Application archives cannot supply either.
use super::{ApplicationPolicy, ConfigurationError, FieldViolation, RuntimeInventory, RuntimeRead};
use isoplane_contracts::{config::AppManifest, identity::RuntimeVersion};
use isoplane_providers::artifact_manager::ReleaseAuthority;
use isoplane_sandbox::wasm_sandbox::{
    api::{ModuleInput, ModuleProfile, ModulePurpose},
    image::runtime::RuntimeSource,
    WasmSandbox,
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
    fn signer(&self) -> Result<[u8; 32], FieldViolation> {
        let mut key = [0u8; 32];
        hex::decode_to_slice(&self.public_key, &mut key).map_err(|_| {
            FieldViolation::Preparation(
                "runtime_release.public_key requires 64 hexadecimal digits".into(),
            )
        })?;
        ReleaseAuthority::validate_pin(&self.name, &key).map_err(|_| {
            FieldViolation::Preparation("runtime_release name or key is invalid".into())
        })?;
        Ok(key)
    }

    pub(super) fn validate(&self) -> Result<(), FieldViolation> {
        semver::Version::parse(&self.sdk_version).map_err(|_| {
            FieldViolation::Preparation("runtime_release requires an exact SDK version".into())
        })?;
        self.signer()?;
        Ok(())
    }

    pub(crate) fn authority(
        &self,
        policy: &AppManifest,
        engine: &WasmSandbox,
        module: ModuleInput,
    ) -> Result<(ReleaseAuthority, RuntimeSource), ConfigurationError> {
        let runtime = RuntimeVersion::SharedRuntime {
            sdk_version: self.sdk_version.clone(),
        };
        let source = RuntimeSource {
            module,
            engine: engine.configuration(),
            policy: ModuleProfile::for_application(runtime, policy, ModulePurpose::Baseline),
        };
        let profile = source
            .baseline_profile(engine)
            .map_err(|_| FieldViolation::Preparation("invalid runtime release profile".into()))?;
        let authority = ReleaseAuthority::new(&self.name, self.signer()?, profile)
            .map_err(|_| FieldViolation::Preparation("invalid runtime release identity".into()))?;
        Ok((authority, source))
    }

    pub(crate) fn approve(
        &self,
        inventory: &RuntimeInventory,
        app: &AppManifest,
        engine: &WasmSandbox,
    ) -> Result<(ReleaseAuthority, RuntimeSource), ConfigurationError> {
        let runtime = inventory
            .releases()
            .find(|r| r.sdk() == self.sdk_version)
            .ok_or_else(|| {
                ConfigurationError::InvalidInventory(format!(
                    "runtime release requires SDK {}",
                    self.sdk_version
                ))
            })?;
        let bytes = runtime.verified_bytes().map_err(|reason| match reason {
            RuntimeRead::Changed => ConfigurationError::InvalidInventory(format!(
                "runtime for SDK {} changed",
                self.sdk_version
            )),
            RuntimeRead::Read(error) => ConfigurationError::InvalidInventory(format!(
                "reading runtime for SDK {}: {error}",
                self.sdk_version
            )),
        })?;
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
