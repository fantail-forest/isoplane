//! Bind a producer to the host's runtime and policy before it can request
//! a preparation. The catalog receives no compiler or executable bytes.
use super::{InstallationInput, InstallationPreparation};
use crate::{
    artifacts::{BundleInput, BundleLease, RuntimeProvision},
    catalog::{DeploymentLock, InstallationError, StagedRecord},
};
use isoplane_contracts::{
    capacity::InitializationLimits, config::AppManifest, identity::SettingsSnapshot,
    lifecycle::PublicationCondition,
};
use isoplane_providers::artifact_manager::{ArtifactError, ReleaseAuthority};
#[cfg(feature = "local-build")]
use isoplane_runtime_build::baseline::NativeStorage;
use isoplane_sandbox::wasm_sandbox::{ApplicationBundle, PreparationNetwork, WasmSandbox};
use std::sync::Arc;

/// One trusted source of runtime code for the entire attempt. A released
/// runtime is usable even when the local compiler directory is unavailable.
pub(crate) struct InstallationTarget {
    engine: Arc<WasmSandbox>,
    provision: RuntimeProvision,
    limits: InitializationLimits,
}

impl InstallationTarget {
    pub(crate) fn open(
        _producer: &DeploymentLock,
        engine: Arc<WasmSandbox>,
        release: Option<ReleaseAuthority>,
        limits: InitializationLimits,
    ) -> Result<Self, InstallationError> {
        let provision = match release {
            Some(authority) => RuntimeProvision::Released(Arc::new(authority)),
            #[cfg(not(feature = "local-build"))]
            None => return Err(InstallationError::Denied),
            #[cfg(feature = "local-build")]
            None => {
                let directory = _producer.compiler_directory()?;
                // SAFETY: the directory belongs to the installation verified
                // by begin. Only its local compiler can populate the cache.
                let compiler = unsafe { NativeStorage::from_trusted_directory(directory) }
                    .map_err(crate::catalog::InstallationStorage::RuntimeCache)?;
                RuntimeProvision::Local(compiler)
            }
        };
        Ok(Self {
            engine,
            provision,
            limits,
        })
    }

    /// Only the catalog can bind the condition to a staged record. Pass
    /// it the immutable policy and condition without granting cache access.
    pub(crate) fn bind(
        self,
        lease: BundleLease,
        settings: SettingsSnapshot,
        network: PreparationNetwork,
        create: impl FnOnce(
            AppManifest,
            PublicationCondition,
        ) -> Result<StagedRecord, InstallationError>,
    ) -> Result<InstallationPreparation, InstallationError> {
        let BundleInput { policy, package } = lease.into_input(settings.revision())?;
        let bundle = ApplicationBundle::new(
            package.module,
            self.engine.configuration(),
            package.runtime,
            &policy,
            package.files,
            Some(network),
            self.limits,
        );
        let condition = bundle
            .staged_condition(&settings, 1)
            .map_err(|_| ArtifactError::Corrupt)?;
        let record = create(policy, condition)?;
        Ok(InstallationPreparation::new(InstallationInput {
            record,
            settings,
            bundle,
            engine: self.engine,
            provision: self.provision,
        }))
    }
}
