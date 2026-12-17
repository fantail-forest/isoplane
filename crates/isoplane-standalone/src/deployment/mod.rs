//! Coordinates one offline selection or live handoff. There is no
//! listener, serving registry or execution pool in the deploy command.
use isoplane_contracts::{
    capacity::{ExecutionCapacity, InitializationLimits},
    config::AppManifest,
    lifecycle::{ApplicationLifecycle, PreparationReport},
};
use isoplane_execution::execution_engine::ExecutionEngine;
use isoplane_local::catalog::{
    DeploymentInstallation, InstallationLease, InstallationRequest, OfflineSelection,
    StagedRevision,
};
use isoplane_runtime_build::compilation_cache::CompilationCache;
use isoplane_sandbox::wasm_sandbox::WasmSandbox;
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

use crate::{
    capacity::{CapacityLimits, LocalExecutionCapacity},
    configuration::{CommandInputs, ServerConfiguration},
    control_channel::{Activation, ControlChannel, ControlError},
    package::PackageInput,
};

mod report;
pub use report::{DeployError, DeployReport, InitializationFailure};

#[cfg(any(test, feature = "test-util"))]
mod testing;

/// All inputs are borrowed until the selected handoff finishes.
pub struct DeployRequest<'a> {
    pub configuration: &'a CommandInputs,
    pub application: &'a str,
    pub bundle: &'a Path,
    pub stop: &'a CancellationToken,
}

pub struct DeploymentProducer {
    installation: DeploymentInstallation,
    lease: InstallationLease,
    capacity: Arc<dyn ExecutionCapacity>,
}

impl DeploymentProducer {
    fn acquire(
        cfg: &CommandInputs,
        capacity: Arc<dyn ExecutionCapacity>,
    ) -> Result<Self, DeployError> {
        let installation =
            DeploymentInstallation::configured(&cfg.owner, cfg.application_settings.clone())
                .map_err(|error| DeployError::Configuration(error.into()))?;
        // SAFETY: the private installation is controlled by this operator.
        // Only this installation's compiler and publisher can supply native images.
        let lease = unsafe { installation.begin(&cfg.data_dir) }.map_err(DeployError::Lock)?;
        Ok(Self {
            installation,
            lease,
            capacity,
        })
    }

    fn request(
        cfg: &CommandInputs,
        policy: &AppManifest,
        engine: Arc<WasmSandbox>,
        limits: InitializationLimits,
        release: Option<isoplane_providers::artifact_manager::ReleaseAuthority>,
    ) -> anyhow::Result<InstallationRequest> {
        use isoplane_local::artifacts::RuntimeProvision;
        let provision = match release {
            Some(policy) => RuntimeProvision::Released(Arc::new(policy)),
            None => {
                // SAFETY: this protected cache receives only the local
                // compiler's atomic output, never package-supplied code.
                RuntimeProvision::Local(unsafe {
                    CompilationCache::from_trusted_directory(cfg.data_dir.join("artifacts"))?
                })
            }
        };
        Ok(InstallationRequest {
            network: crate::configuration::initialization_network(cfg, policy, Vec::new()),
            policy: policy.clone(),
            engine,
            provision,
            limits,
        })
    }

    async fn prepare(
        &self,
        stage: &StagedRevision,
        stop: &CancellationToken,
    ) -> Result<PreparationReport, DeployError> {
        let lifecycle = ExecutionEngine::producer(self.capacity.clone(), stage.artifacts());
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => Err(DeployError::Cancelled),
            result=lifecycle.prepare(stage.revision(),stage.runtime()) => result.map_err(|failure| {
                DeployError::Preparation {
                    failure: Box::new(failure),
                    initialization: InitializationFailure::from_capture(lifecycle.diagnostic(stage.revision()).as_deref()),
                }
            }),
        };
        // Join work that crossed its commit point even if the caller left.
        // The installation remains exclusively held during that cleanup.
        lifecycle.close().await;
        result
    }

    pub async fn deploy(request: DeployRequest<'_>) -> Result<DeployReport, DeployError> {
        let DeployRequest {
            configuration: cfg,
            application,
            bundle,
            stop,
        } = request;
        let verified = ServerConfiguration::validate(cfg.clone())
            .map_err(|error| DeployError::Configuration(error.into()))?;
        let cfg = verified.inputs();
        let app = cfg
            .apps
            .iter()
            .find(|item| item.manifest.name == application)
            .ok_or_else(|| {
                DeployError::Configuration(anyhow::anyhow!(
                    "application {application} is not configured"
                ))
            })?;
        let policy = cfg.preparation.as_ref().ok_or_else(|| {
            DeployError::Configuration(anyhow::anyhow!(
                "local deployment requires [preparation] runtime and initialization settings"
            ))
        })?;
        if stop.is_cancelled() {
            return Err(DeployError::Cancelled);
        }
        let capacity = Arc::new(LocalExecutionCapacity::new(CapacityLimits::server(cfg)));
        let producer = Self::acquire(cfg, capacity)?;
        let inventory = ServerConfiguration::inventory(&verified)
            .map_err(|error| DeployError::Configuration(error.into()))?
            .ok_or_else(|| {
                DeployError::Configuration(anyhow::anyhow!(
                    "preparation.runtimes must name the installed SDK runtime directory"
                ))
            })?;
        let reader = crate::package::ApplicationPackageReader::new(
            inventory.restrict(app.runtime_release.as_ref()),
        );
        let package = reader.read(PackageInput {
            path: bundle,
            policy: &app.manifest,
        })?;
        if stop.is_cancelled() {
            return Err(DeployError::Cancelled);
        }
        let inputs = (|| {
            let engine = Arc::new(WasmSandbox::new(verified.profile())?);
            let pin = app
                .runtime_release
                .as_ref()
                .map(|pin| {
                    pin.authority(&app.manifest, &engine, package.module.clone())
                        .map(|(authority, _)| authority)
                })
                .transpose()?;
            Self::request(cfg, &app.manifest, engine, policy.limits(), pin)
        })()
        .map_err(DeployError::Configuration)?;
        let stage = producer
            .installation
            .stage(&producer.lease, package, inputs)
            .await
            .map_err(DeployError::Stage)?;
        let report = producer.prepare(&stage, stop).await?;
        let selection = producer
            .installation
            .select_offline(&producer.lease, stage, &report.template, stop)
            .await
            .map_err(DeployError::selection)?;
        let live = match selection {
            OfflineSelection::Committed => None,
            OfflineSelection::LiveOwner(receipt) => {
                let command = Activation::new(&cfg.owner, &app.hosts, *receipt);
                let result = ControlChannel::client(producer.lease.operator())
                    .activate(command, stop)
                    .await;
                if !matches!(result, Err(ControlError::Unconfirmed(_))) {
                    producer.lease.confirmed_handoff();
                }
                Some(result.map_err(DeployError::control)?)
            }
        };
        Ok(DeployReport::from_preparation(report, live))
    }
}
