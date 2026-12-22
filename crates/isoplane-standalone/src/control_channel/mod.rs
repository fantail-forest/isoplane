//! Live commands and startup use disjoint authority. The deployment
//! process only constructs the client, never a server or a route table.
use crate::configuration::InstalledSdks;
use isoplane_contracts::config::{AppManifest, GuestMemoryBytes};
use isoplane_contracts::{
    identity::DeploymentId,
    lifecycle::{ApplicationLifecycle, LifecycleError, TemplateReference},
};
use isoplane_local::{
    artifacts::DeploymentReceipt,
    catalog::{
        CandidateInventory, PublicationError, RoutePublication, RouteStatus, SelectionError,
        StartupGuard,
    },
};
use isoplane_providers::application_metadata_source::ConfiguredHosts;
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc};
use tokio_util::sync::CancellationToken;

mod socket;
pub use socket::OperatorSocket;
pub(crate) use socket::{BoundSocket, OperatorBinding};
mod listener;
use listener::CommandListener;
mod startup;
use startup::{InstalledSelections, StartupReconciliation};

/// Outcome of acquiring, sending or processing an operator command.
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    /// The daemon could not bind its operator endpoint.
    #[error("binding deployment socket: {0}")]
    Bind(#[source] io::Error),
    /// The command or reply could not be represented in a bounded frame.
    #[error("invalid or oversized activation frame")]
    InvalidFrame,
    /// This owner cannot request the operation.
    #[error(transparent)]
    Denied(ControlCause),
    /// A dependency prevented the exchange or startup read.
    #[error(transparent)]
    Unavailable(ControlCause),
    /// A full command was sent, but the caller could not determine its outcome.
    #[error("no activation acknowledgement: {0}")]
    Unconfirmed(#[source] Box<ControlError>),
    /// The receiver or startup reconciliation declined the operation.
    #[error(transparent)]
    Rejected(ControlCause),
    /// Intake stopped or sending was cancelled before the handoff.
    #[error("control channel shut down")]
    Shutdown,
}

impl From<ControlCause> for ControlError {
    fn from(cause: ControlCause) -> Self {
        use isoplane_providers::application_metadata_source::LookupError;
        match &cause {
            ControlCause::Owner => Self::Denied(cause),
            ControlCause::Transport(_) => Self::Unavailable(cause),
            ControlCause::Inventory(failure) => match failure.reason() {
                LookupError::Unknown => Self::Rejected(cause),
                LookupError::Denied => Self::Denied(cause),
                LookupError::Unavailable => Self::Unavailable(cause),
            },
            _ => Self::Rejected(cause),
        }
    }
}

/// The local reason survives classification. A decoded negative reply
/// carries only the text sent by the installation owner.
#[derive(Debug, thiserror::Error)]
pub enum ControlCause {
    /// The command names a different installation owner.
    #[error("activation belongs to another owner")]
    Owner,
    /// The operator endpoint could not complete the exchange.
    #[error("running daemon unavailable for activation: {0}")]
    Transport(#[source] io::Error),
    /// The running host refused the application policy.
    #[error(transparent)]
    Policy(#[from] crate::configuration::ConfigurationError),
    /// The receipt is invalid for the requested activation.
    #[error("invalid deployment receipt")]
    Receipt,
    /// The named application needs a new deployment under its current policy.
    #[error("application {0} policy changed; redeploy its bundle before restart")]
    Drift(String),
    /// The deployment does not identify a shared runtime.
    #[error("installed deployments must use a shared runtime")]
    Platform,
    /// The server lacks the SDK runtime named by the receipt.
    #[error("installed deployment {version} was prepared on SDK {sdk}'s runtime, which this server does not install")]
    Runtime { version: DeploymentId, sdk: String },
    /// Startup could not acquire a complete selection inventory.
    #[error(transparent)]
    Inventory(#[from] SelectionError),
    /// The candidate receipt could not be pinned.
    #[error("activation candidate: {0}")]
    Candidate(isoplane_providers::application_metadata_source::RecordError),
    /// Execution refused to register the image.
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    /// The route writer could not perform or confirm the change.
    #[error(transparent)]
    Publication(#[from] PublicationError),
    /// A negative acknowledgement received over the operator socket.
    #[error("{0}")]
    Remote(String),
}

/// One complete request to activate a verified installation receipt.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activation {
    owner: String,
    hosts: ConfiguredHosts,
    receipt: DeploymentReceipt,
}

impl Activation {
    /// Take the receipt and copy its requested owner and ordered hosts.
    pub fn new(owner: &str, hosts: &ConfiguredHosts, receipt: DeploymentReceipt) -> Self {
        Self {
            owner: owner.into(),
            hosts: hosts.clone(),
            receipt,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    from = "(bool,Option<DeploymentId>)",
    into = "(bool,Option<DeploymentId>)"
)]
/// A successful acknowledgement. A pending deployment can still roll back.
pub struct ActivationReply {
    /// First use has yet to decide whether to select this deployment.
    pub pending: bool,
    /// Earlier version still held by existing requests.
    pub draining: Option<DeploymentId>,
}

impl From<RouteStatus> for ActivationReply {
    fn from(status: RouteStatus) -> Self {
        Self {
            pending: status.pending,
            draining: status.draining,
        }
    }
}
impl From<(bool, Option<DeploymentId>)> for ActivationReply {
    fn from((pending, draining): (bool, Option<DeploymentId>)) -> Self {
        Self { pending, draining }
    }
}
impl From<ActivationReply> for (bool, Option<DeploymentId>) {
    fn from(reply: ActivationReply) -> Self {
        (reply.pending, reply.draining)
    }
}

/// The operator endpoint. A producer receives a client bound to an
/// installation. Only runtime assembly constructs the server role.
pub struct ControlChannel<Role>(Role);

/// Result of transferring the complete startup inventory to the live server.
#[derive(Debug)]
pub struct StartupReport {
    /// Number of selected registrations restored across all configured applications.
    pub restored: usize,
}

/// Reconciliation is the only way to obtain a live server for an
/// installation. The startup inventory is released at that handoff.
pub(crate) struct Restoring {
    commands: CommandListener,
    startup: StartupReconciliation,
}

/// The live listener holds no access to the startup inventory.
pub struct Server {
    commands: CommandListener,
}

struct Installation {
    owner: String,
    sdks: InstalledSdks,
}

impl Installation {
    fn check_runtime(&self, reference: &TemplateReference) -> Result<(), ControlCause> {
        if reference.revision.version.as_str().trim().is_empty() {
            return Err(ControlCause::Receipt);
        }
        let sdk = reference
            .runtime
            .shared_runtime_sdk_version()
            .ok_or(ControlCause::Platform)?;
        if !self.sdks.supports(sdk) {
            return Err(ControlCause::Runtime {
                sdk: sdk.to_owned(),
                version: reference.revision.version.clone(),
            });
        }
        Ok(())
    }
}

pub(crate) struct StartupApplication {
    pub(crate) manifest: AppManifest,
    pub(crate) hosts: ConfiguredHosts,
}

/// Assembly grants two independent reads, both bound to this installation.
pub(crate) struct OperatorInputs {
    pub(crate) owner: String,
    pub(crate) memory_ceiling: GuestMemoryBytes,
    pub(crate) applications: Vec<StartupApplication>,
    pub(crate) sdks: InstalledSdks,
    pub(crate) selections: InstalledSelections,
    pub(crate) candidates: CandidateInventory,
    pub(crate) restoration: RoutePublication<isoplane_local::catalog::StartupRoutes>,
    pub(crate) commands: RoutePublication,
}

impl ControlChannel<Restoring> {
    pub(crate) fn server(inputs: OperatorInputs, lifecycle: Arc<dyn ApplicationLifecycle>) -> Self {
        let installed = Arc::new(Installation {
            owner: inputs.owner,
            sdks: inputs.sdks,
        });
        Self(Restoring {
            commands: CommandListener::new(
                installed.clone(),
                inputs.memory_ceiling,
                inputs.candidates,
                lifecycle.clone(),
                inputs.commands,
            ),
            startup: StartupReconciliation::new(
                installed,
                inputs.applications,
                inputs.selections,
                lifecycle,
                inputs.restoration,
            ),
        })
    }

    pub(crate) async fn reconcile(
        self,
        guard: &mut StartupGuard,
    ) -> Result<(StartupReport, ControlChannel<Server>), ControlError> {
        let report = self.0.startup.reconcile(guard).await?;
        Ok((
            report,
            ControlChannel(Server {
                commands: self.0.commands,
            }),
        ))
    }

    /// Ephemeral fixtures have already published their own selections.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn fixture(self) -> ControlChannel<Server> {
        ControlChannel(Server {
            commands: self.0.commands,
        })
    }
}

impl ControlChannel<Server> {
    /// Serve operator requests until cancellation. Commands already handed to the route
    /// writer keep their own decision.
    pub async fn listen(
        &self,
        socket: OperatorSocket,
        stop: &CancellationToken,
    ) -> Result<(), ControlError> {
        self.0.commands.listen(socket, stop).await
    }
}
