//! Bind a producer to the host's runtime and policy before it can request
//! a preparation. The catalog receives no compiler or executable bytes.
use super::InstallationInput;
use crate::{
    artifacts::{BundleInput, BundleLease, RuntimeProvision},
    catalog::{AdmittedPackage, DeploymentLock, InstallationError, StagedRecord},
};
use isoplane_contracts::{
    capacity::InitializationLimits,
    config::AppManifest,
    identity::{Revision, SettingsSnapshot},
    lifecycle::PublicationCondition,
};
use isoplane_providers::artifact_manager::{ArtifactError, ReleaseAuthority};
#[cfg(feature = "local-build")]
use isoplane_runtime_build::baseline::NativeStorage;
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBundle, NetworkAuthority, PreparationNetwork, WasmSandbox,
};
use std::sync::Arc;

/// Operator policy for one admitted package. The caller supplies no path
/// or compiler. A pinned release excludes access to local compilation.
pub struct InstallationRequest {
    /// Admitted application identity and resource limits.
    pub policy: AppManifest,
    /// Host that verifies the runtime and restores the captured application for readback.
    pub engine: Arc<WasmSandbox>,
    /// Require this installed release. Omitting it requests the local builder and fails
    /// when local builds are disabled.
    pub release: Option<ReleaseAuthority>,
    /// Network policy and services available during application initialization.
    pub network: PreparationNetwork,
    /// Wall time, occupancy and diagnostic limits for initialization.
    pub limits: InitializationLimits,
}

/// One trusted source of runtime code for the entire attempt. A released
/// runtime is usable even when the local compiler directory is unavailable.
pub(crate) struct InstallationTarget<Inputs = BundleInput> {
    inputs: Inputs,
    engine: Arc<WasmSandbox>,
    provision: RuntimeProvision,
    network: PreparationNetwork,
    limits: InitializationLimits,
}

impl InstallationRequest {
    pub(crate) fn open(
        self,
        _producer: &DeploymentLock,
        package: AdmittedPackage,
    ) -> Result<InstallationTarget, InstallationError> {
        let provision = match self.release {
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
        Ok(InstallationTarget {
            inputs: BundleInput {
                policy: self.policy,
                package,
            },
            engine: self.engine,
            provision,
            network: self.network,
            limits: self.limits,
        })
    }
}

impl InstallationTarget {
    pub(crate) fn application(&self) -> &str {
        &self.inputs.policy.name
    }

    /// Split the portable files from the deployment settings. The stager
    /// gets only the former. Only the latter can accept a checked lease.
    pub(crate) fn authorize(
        mut self,
        owner: &str,
        settings: SettingsSnapshot,
    ) -> Result<(BundleInput, InstallationTarget<SettingsSnapshot>), InstallationError> {
        let grant = settings
            .authorize(owner, settings.revision())
            .map_err(|_| InstallationError::Denied)?;
        if self.network.tenant != owner
            || self.network.allowlist != self.inputs.policy.bindings.fetch_allowlist
        {
            return Err(InstallationError::Denied);
        }
        let NetworkAuthority::Public { exceptions, .. } = &mut self.network.destinations else {
            return Err(InstallationError::Denied);
        };
        let destinations = grant.destinations();
        if !exceptions.is_empty() && exceptions.as_slice() != destinations.as_ref() {
            return Err(InstallationError::Denied);
        }
        *exceptions = destinations.to_vec();
        Ok((
            self.inputs,
            InstallationTarget {
                inputs: settings,
                network: self.network,
                engine: self.engine,
                provision: self.provision,
                limits: self.limits,
            },
        ))
    }
}

impl InstallationTarget<SettingsSnapshot> {
    pub(crate) fn revision(&self) -> &Revision {
        self.inputs.revision()
    }

    /// Only the catalog can bind the condition to a staged record. Pass
    /// it the immutable policy and condition without granting cache access.
    pub(crate) fn bind(
        self,
        lease: BundleLease,
        create: impl FnOnce(
            AppManifest,
            PublicationCondition,
        ) -> Result<StagedRecord, InstallationError>,
    ) -> Result<InstallationInput, InstallationError> {
        let settings = self.inputs;
        let BundleInput { policy, package } = lease.into_input(settings.revision())?;
        let bundle = ApplicationBundle::new(
            package.module,
            self.engine.configuration(),
            package.runtime,
            &policy,
            package.files,
            Some(self.network),
            self.limits,
        );
        let condition = bundle
            .staged_condition(&settings, 1)
            .map_err(|_| ArtifactError::Corrupt)?;
        let record = create(policy, condition)?;
        Ok(InstallationInput {
            record,
            settings,
            bundle,
            engine: self.engine,
            provision: self.provision,
        })
    }
}
