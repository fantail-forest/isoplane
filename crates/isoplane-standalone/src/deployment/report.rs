//! Operator-visible measurements and typed phase failures. Guest text
//! cannot cross this boundary, even through an error's source chain.
use crate::control_channel::{ActivationReply, ControlError};
use isoplane_contracts::{
    capacity::CapacityError,
    identity::DeploymentId,
    lifecycle::{
        CapabilityCount, LifecycleError, PreparationFailure, PreparationReport, PreparationWarning,
    },
};
use isoplane_local::catalog::InstallationError;
#[cfg(feature = "local-build")]
use isoplane_local::catalog::InstallationStorage;
use isoplane_sandbox::wasm_sandbox::{CaptureError, Completion};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error("deployment configuration: {0}")]
    Configuration(#[from] SetupError),
    #[error("acquiring deployment lock: {0}")]
    Lock(#[source] InstallationError),
    #[error("application package: {0}")]
    Package(#[from] crate::package::PackageError),
    #[error("staging application: {0}")]
    Stage(#[source] InstallationError),
    #[error("{failure}{initialization}")]
    Preparation {
        #[source]
        failure: Box<PreparationFailure>,
        initialization: InitializationFailure,
    },
    #[error("deployment cancelled before handoff")]
    Cancelled,
    #[error("selecting deployment: {0}")]
    Selection(#[source] SelectionFailure),
    #[error("could not confirm activation: {0}")]
    Unconfirmed(#[source] SelectionFailure),
}

/// Failure before the deployment command could stage the configured application.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error(transparent)]
    Invalid(#[from] crate::configuration::ConfigurationError),
    #[error(transparent)]
    Settings(#[from] isoplane_local::settings::SourceError),
    #[error("application `{0}` is not configured")]
    Application(String),
    #[error("local deployment requires [preparation] runtime and initialization settings")]
    Preparation,
    #[error("preparation.runtimes must name the installed SDK runtime directory")]
    Inventory,
    #[error(transparent)]
    #[cfg(feature = "local-build")]
    Cache(InstallationStorage),
    #[error("deployment input worker unavailable")]
    Worker,
}

/// Preserve the authority that made or attempted the selection.
#[derive(Debug, thiserror::Error)]
pub enum SelectionFailure {
    #[error(transparent)]
    Offline(#[from] InstallationError),
    #[error(transparent)]
    Live(#[from] ControlError),
}

impl From<PreparationFailure<Option<Arc<CaptureError>>>> for DeployError {
    fn from(failure: PreparationFailure<Option<Arc<CaptureError>>>) -> Self {
        if failure.cause == LifecycleError::Stopped {
            return Self::Cancelled;
        }
        Self::Preparation {
            initialization: InitializationFailure::from_capture(failure.diagnostic.as_deref()),
            failure: Box::new(failure.into_report()),
        }
    }
}

impl DeployError {
    pub(super) fn stage(error: InstallationError) -> Self {
        match error {
            #[cfg(feature = "local-build")]
            InstallationError::Unavailable(cause @ InstallationStorage::RuntimeCache(_)) => {
                Self::Configuration(SetupError::Cache(cause))
            }
            InstallationError::Unconfirmed(_) => Self::Unconfirmed(error.into()),
            other => Self::Stage(other),
        }
    }

    pub(super) fn selection(error: InstallationError) -> Self {
        match error {
            InstallationError::Cancelled => Self::Cancelled,
            InstallationError::Unconfirmed(_) => Self::Unconfirmed(error.into()),
            _ => Self::Selection(error.into()),
        }
    }
    pub(super) fn control(error: ControlError) -> Self {
        match error {
            ControlError::Shutdown => Self::Cancelled,
            ControlError::Unconfirmed(_) => Self::Unconfirmed(error.into()),
            _ => Self::Selection(error.into()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InitializationFailure {
    #[error(" (forbidden import {import}, {completion:?})")]
    Forbidden {
        import: String,
        completion: Completion,
    },
    #[error(" ({0:?})")]
    Completion(Completion),
    #[error(" ({0})")]
    Capacity(CapacityError),
    #[error(" (cannot initialize the system name resolver)")]
    Resolver,
    #[error("")]
    NoDetails,
}

impl InitializationFailure {
    fn from_capture(cause: Option<&CaptureError>) -> Self {
        match cause {
            Some(CaptureError::ForbiddenCapability {
                import, completion, ..
            }) => Self::Forbidden {
                import: import.clone(),
                completion: *completion,
            },
            Some(CaptureError::Initialization { completion, .. }) => Self::Completion(*completion),
            Some(CaptureError::Capacity(reason)) => Self::Capacity(*reason),
            Some(CaptureError::Resolver(_)) => Self::Resolver,
            // Only validated names and typed outcomes cross the operator boundary.
            _ => Self::NoDetails,
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct DeployReport {
    pub app: String,
    pub deployment: DeploymentId,
    pub restart_required: bool,
    pub activation_pending: bool,
    pub draining: Option<DeploymentId>,
    pub initialization: Initialization,
    pub stages: [Stage; 3],
    pub reused: bool,
    pub warnings: Vec<&'static str>,
}

#[derive(Debug, serde::Serialize)]
pub struct Initialization {
    pub preparation_occupancy_ns: Option<u64>,
    pub pal_calls: Vec<CapabilityCount>,
    pub logs: [String; 0],
    pub compiled: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct Stage {
    pub name: &'static str,
    /// A missing duration denotes a skipped phase on reuse.
    pub ms: Option<f64>,
}

impl DeployReport {
    pub(super) fn from_preparation(
        report: PreparationReport,
        live: Option<ActivationReply>,
    ) -> Self {
        let revision = report.template.revision;
        let stages = report.stages;
        Self {
            app: revision.app,
            deployment: revision.version,
            restart_required: live.is_none(),
            activation_pending: live.as_ref().is_some_and(|reply| reply.pending),
            draining: live.and_then(|reply| reply.draining),
            initialization: Initialization {
                preparation_occupancy_ns: report
                    .occupied
                    .map(|duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)),
                pal_calls: report.capabilities,
                logs: [],
                compiled: report.compiled,
            },
            stages: [
                Stage {
                    name: "preinit",
                    ms: stages.preinit_ms,
                },
                Stage {
                    name: "prepared_encoding",
                    ms: stages.prepared_encoding_ms,
                },
                Stage {
                    name: "publish",
                    ms: stages.publish_ms,
                },
            ],
            reused: report.reused,
            warnings: report
                .warnings
                .into_iter()
                .map(|warning| match warning {
                    PreparationWarning::GuestOutputWithheld => "guest output withheld",
                })
                .collect(),
        }
    }
}
