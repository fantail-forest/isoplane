//! Live commands and startup use disjoint authority. The deployment
//! process only constructs the client, never a server or a route table.
use crate::{config::NodeConfig, package::ApplicationPackageReader};
use isoplane_contracts::lifecycle::{ApplicationLifecycle, LifecycleError};
use isoplane_local::{
    artifacts::{DeploymentReceipt, LocalArtifactStore},
    catalog::{
        DeploymentRecords, PublicationError, RecordError, RoutePublication, RouteStatus,
        StartupGuard,
    },
};
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc};
use tokio_util::sync::CancellationToken;

mod socket;
pub(crate) use socket::OperatorSocket;
mod listener;
use listener::CommandListener;
mod startup;
use startup::StartupReconciliation;

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("binding deployment socket: {0}")]
    Bind(#[source] io::Error),
    #[error("invalid or oversized activation frame")]
    InvalidFrame,
    #[error("activation belongs to another owner")]
    Denied,
    #[error("running daemon unavailable for activation: {0}")]
    Unavailable(#[source] io::Error),
    #[error("no activation acknowledgement: {0}")]
    Unconfirmed(#[source] Box<ControlError>),
    #[error(transparent)]
    Rejected(#[from] Rejection),
    #[error("control channel shut down")]
    Shutdown,
}

#[derive(Debug, thiserror::Error)]
pub enum Rejection {
    #[error(transparent)]
    Policy(#[from] crate::config::ConfigError),
    #[error("invalid deployment receipt")]
    Receipt,
    #[error("application {0} policy changed; redeploy its bundle before restart")]
    Drift(String),
    #[error("installed deployments must use a shared runtime")]
    Platform,
    #[error("installed deployment {version} was prepared on SDK {sdk}'s runtime, which this server does not install")]
    Runtime { version: String, sdk: String },
    #[error(transparent)]
    Storage(#[from] RecordError),
    #[error(transparent)]
    Inventory(#[from] isoplane_providers::application_metadata_source::LookupError),
    #[error(transparent)]
    Artifact(#[from] isoplane_providers::artifact_manager::ArtifactError),
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    #[error(transparent)]
    Publication(#[from] PublicationError),
    #[error("{0}")]
    Remote(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Activation {
    owner: String,
    hosts: Vec<String>,
    receipt: DeploymentReceipt,
}

impl Activation {
    pub(crate) fn new(owner: &str, hosts: &[String], receipt: DeploymentReceipt) -> Self {
        Self {
            owner: owner.into(),
            hosts: hosts.to_vec(),
            receipt,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "(bool,Option<String>)", into = "(bool,Option<String>)")]
pub(crate) struct ActivationReply {
    pub(crate) pending: bool,
    pub(crate) draining: Option<String>,
}

impl From<RouteStatus> for ActivationReply {
    fn from(status: RouteStatus) -> Self {
        Self {
            pending: status.pending,
            draining: status.draining,
        }
    }
}
impl From<(bool, Option<String>)> for ActivationReply {
    fn from((pending, draining): (bool, Option<String>)) -> Self {
        Self { pending, draining }
    }
}
impl From<ActivationReply> for (bool, Option<String>) {
    fn from(reply: ActivationReply) -> Self {
        (reply.pending, reply.draining)
    }
}

pub(crate) struct ControlChannel<Role>(Role);

/// Components receive a bound set of reads and explicit lifecycle and
/// publication handles. Neither can create new deployment inputs.
pub(crate) struct Server {
    commands: CommandListener,
    startup: StartupReconciliation,
}

struct Installation {
    configuration: Arc<NodeConfig>,
    records: DeploymentRecords,
    inventory: Option<ApplicationPackageReader>,
    images: Arc<LocalArtifactStore>,
}

impl Installation {
    fn check_runtime(&self, receipt: &DeploymentReceipt) -> Result<(), Rejection> {
        if receipt.version.trim().is_empty() || receipt.template().is_err() {
            return Err(Rejection::Receipt);
        }
        let sdk = receipt
            .runtime_profile
            .shared_runtime_sdk_version()
            .ok_or(Rejection::Platform)?;
        if !self
            .inventory
            .as_ref()
            .is_some_and(|reader| reader.supports(sdk))
        {
            return Err(Rejection::Runtime {
                sdk: sdk.to_owned(),
                version: receipt.version.clone(),
            });
        }
        Ok(())
    }
}

impl ControlChannel<Server> {
    pub(crate) fn server(
        configuration: Arc<NodeConfig>,
        records: DeploymentRecords,
        inventory: Option<ApplicationPackageReader>,
        images: Arc<LocalArtifactStore>,
        lifecycle: Arc<dyn ApplicationLifecycle>,
        routes: Arc<RoutePublication>,
    ) -> Self {
        let installed = Arc::new(Installation {
            configuration,
            records,
            inventory,
            images,
        });
        Self(Server {
            commands: CommandListener::new(installed.clone(), lifecycle.clone(), routes.clone()),
            startup: StartupReconciliation::new(installed, lifecycle, routes),
        })
    }

    pub(crate) async fn reconcile(&self, guard: &mut StartupGuard) -> Result<usize, ControlError> {
        Ok(self.0.startup.reconcile(guard).await?)
    }

    pub(crate) async fn listen(
        &self,
        listener: tokio::net::UnixListener,
        stop: &CancellationToken,
    ) -> Result<(), ControlError> {
        self.0.commands.listen(listener, stop).await
    }
}
