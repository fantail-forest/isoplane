//! Coordinates one offline selection or live handoff. There is no
//! listener, serving registry or execution pool in the deploy command.
use isoplane_contracts::lifecycle::{ApplicationLifecycle, PreparationReport};
use isoplane_execution::execution_engine::PreparationAccess;
use isoplane_local::catalog::{
    DeploymentInstallation, InstallationLease, OfflineSelection, StagedRevision,
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

use crate::{
    configuration::{CommandInputs, ServerConfiguration},
    control_channel::{Activation, ControlChannel, ControlError},
    package::{ApplicationPackageReader, PackageInput},
    runtime_assembly,
};

mod report;
use report::DeployReport;
pub use report::{DeployError, InitializationFailure};

#[cfg(any(test, feature = "test-util"))]
mod testing;

/// Validation takes ownership of the command's configuration snapshot.
/// The caller retains the bundle path and cancellation source through handoff.
pub struct DeployRequest<'a> {
    pub configuration: CommandInputs,
    pub application: &'a str,
    pub bundle: &'a Path,
    pub stop: &'a CancellationToken,
}

/// One producer owns the installation until the final offline or live decision.
pub struct DeploymentProducer {
    installation: DeploymentInstallation,
    lease: InstallationLease,
}

impl DeploymentProducer {
    async fn acquire(cfg: &CommandInputs) -> Result<Self, DeployError> {
        let installation =
            DeploymentInstallation::configured(&cfg.owner, cfg.application_settings.clone())
                .map_err(|error| DeployError::Configuration(error.into()))?;
        // SAFETY: the private installation is controlled by this operator.
        // Only this installation's compiler and publisher can supply native images.
        let lease =
            unsafe { installation.begin(&cfg.data_dir).await }.map_err(DeployError::Lock)?;
        Ok(Self {
            installation,
            lease,
        })
    }

    async fn prepare(
        lifecycle: PreparationAccess,
        stage: &StagedRevision,
        stop: &CancellationToken,
    ) -> Result<PreparationReport, DeployError> {
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => Err(DeployError::Cancelled),
            result=lifecycle.prepare(stage.revision(),stage.runtime()) => result.map_err(|failure| {
                DeployError::Preparation {
                    initialization: InitializationFailure::from_capture(failure.diagnostic.as_deref()),
                    failure: Box::new(failure.into_report()),
                }
            }),
        };
        // Join work that crossed its commit point even if the caller left.
        // The installation remains exclusively held during that cleanup.
        lifecycle.close().await;
        result
    }

    /// Validate and stage one package. A verified preparation is required
    /// before selection and only daemon contention permits a live handoff.
    pub async fn deploy(request: DeployRequest<'_>) -> Result<DeployReport, DeployError> {
        let DeployRequest {
            configuration: cfg,
            application,
            bundle,
            stop,
        } = request;
        let verified = tokio::task::spawn_blocking(move || ServerConfiguration::validate(cfg))
            .await
            .map_err(|_| DeployError::Unavailable)?
            .map_err(|error| DeployError::Configuration(error.into()))?;
        let cfg = verified.shared_inputs();
        let app = cfg
            .apps
            .iter()
            .find(|item| item.manifest.name == application)
            .ok_or_else(|| {
                DeployError::Configuration(anyhow::anyhow!(
                    "application `{application}` is not configured"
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
        let producer = Self::acquire(&cfg).await?;
        let bundle = bundle.to_owned();
        let selected = app.clone();
        let policy = policy.clone();
        let cancelled = stop.clone();
        // A large package or a cold runtime must not keep the caller from
        // observing shutdown. Transfer the producer with this work so the
        // installation lock covers every read, including on cancellation.
        let (producer, package, runtime) = tokio::task::spawn_blocking(move || {
            if cancelled.is_cancelled() {
                return Err(DeployError::Cancelled);
            }
            let inventory = ServerConfiguration::inventory(&verified)
                .map_err(|error| DeployError::Configuration(error.into()))?
                .ok_or_else(|| {
                    DeployError::Configuration(anyhow::anyhow!(
                        "preparation.runtimes must name the installed SDK runtime directory"
                    ))
                })?;
            let reader = ApplicationPackageReader::new(
                inventory.restrict(selected.runtime_release.as_ref()),
            );
            let package = reader.read(PackageInput {
                path: &bundle,
                policy: &selected.manifest,
            })?;
            if cancelled.is_cancelled() {
                return Err(DeployError::Cancelled);
            }
            let runtime = runtime_assembly::deployment(&verified, &selected, &policy, &package)
                .map_err(DeployError::Configuration)?;
            Ok((producer, package, runtime))
        })
        .await
        .map_err(|_| DeployError::Unavailable)??;

        let result = async {
            if stop.is_cancelled() {
                return Err(DeployError::Cancelled);
            }
            let (inputs, lifecycle) = runtime;
            let stage = producer
                .installation
                .stage(&producer.lease, package, inputs)
                .await
                .map_err(DeployError::stage)?;
            let report = Self::prepare(lifecycle(&stage), &stage, stop).await?;
            producer
                .select(stage, report, &cfg.owner, &app.hosts, stop)
                .await
        }
        .await;
        producer.lease.close().await;
        result
    }

    /// Consume the prepared revision when selecting it. An ambiguous exchange leaves
    /// the candidate intact for reconciliation by the installation owner.
    async fn select(
        &self,
        stage: StagedRevision,
        report: PreparationReport,
        owner: &str,
        hosts: &[String],
        stop: &CancellationToken,
    ) -> Result<DeployReport, DeployError> {
        let selection = self
            .installation
            .select_offline(&self.lease, stage, &report.template, stop)
            .await
            .map_err(DeployError::selection)?;
        let live = match selection {
            OfflineSelection::Committed => None,
            OfflineSelection::LiveOwner(receipt) => {
                let command = Activation::new(owner, hosts, *receipt);
                let result = ControlChannel::client(self.lease.operator())
                    .activate(command, stop)
                    .await;
                if !matches!(result, Err(ControlError::Unconfirmed(_))) {
                    self.lease.confirmed_handoff();
                }
                Some(result.map_err(DeployError::control)?)
            }
        };
        Ok(DeployReport::from_preparation(report, live))
    }
}
