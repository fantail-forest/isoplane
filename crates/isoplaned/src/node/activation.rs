use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use isoplane_contracts::lifecycle::{RevisionRegistration, SelectionDecision};
use isoplane_local::catalog::PublishedRoute;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use crate::config::{AppConfig, NodeConfig};
use crate::execution::NodeCells;
use crate::installed::{InstalledApplication, InstalledApplications};
use crate::node::Node;
use isoplane_local::artifacts::DeploymentReceipt;

#[derive(Deserialize, Serialize)]
struct Activation {
    owner: String,
    hosts: Vec<String>,
    receipt: DeploymentReceipt,
}

type Reply = Result<(bool, Option<String>), String>;

// Linux resolves the socket under the protected state directory without including
// the operator's installation path in sockaddr_un's short filename field.
fn socket_path(root: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let directory = std::fs::File::open(root)?;
    let path = PathBuf::from(format!(
        "/proc/self/fd/{}/deploy.sock",
        directory.as_raw_fd()
    ));
    Ok((directory, path))
}

pub(super) fn listen(root: &Path) -> anyhow::Result<std::os::unix::net::UnixListener> {
    let (_directory, path) = socket_path(root)?;
    // The daemon lock excludes a live predecessor. A crashed daemon leaves its socket behind.
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_socket(),
                "deploy.sock already exists and is not a socket"
            );
            std::fs::remove_file(&path)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

async fn send(stream: &mut UnixStream, value: &impl Serialize) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(
        bytes.len() <= MAX_MESSAGE_BYTES,
        "activation message too large"
    );
    stream.write_u32(bytes.len().try_into()?).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

const MAX_MESSAGE_BYTES: usize = 2 * crate::installed::MAX_SELECTION_BYTES;

async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> anyhow::Result<T> {
    let length = stream.read_u32().await? as usize;
    anyhow::ensure!(length <= MAX_MESSAGE_BYTES, "activation message too large");
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) async fn activate(
    cfg: &NodeConfig,
    app: &str,
    receipt: DeploymentReceipt,
) -> anyhow::Result<(bool, Option<String>)> {
    let hosts = cfg
        .apps
        .iter()
        .find(|entry| entry.manifest.name == app)
        .context("deployment app is missing from configuration")?
        .hosts
        .clone();
    let (_directory, path) = socket_path(&cfg.data_dir)?;
    let request = Activation {
        owner: cfg.owner.clone(),
        hosts,
        receipt,
    };
    let exchange = || async {
        let mut stream = UnixStream::connect(&path)
            .await
            .context("running daemon unavailable for activation")?;
        send(&mut stream, &request).await?;
        receive::<Reply>(&mut stream).await
    };
    match exchange().await {
        Ok(reply) => reply.map_err(anyhow::Error::msg),
        Err(first) => exchange()
            .await
            .with_context(|| {
                format!(
                    "could not confirm activation of {}@{} after {first:#}",
                    app, request.receipt.version
                )
            })?
            .map_err(anyhow::Error::msg),
    }
}

struct Registration {
    cells: Arc<NodeCells>,
    retirements: tokio_util::task::TaskTracker,
    runtime: tokio::runtime::Handle,
    module: isoplane_contracts::identity::Revision,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let cells = self.cells.clone();
        let module = self.module.clone();
        self.retirements
            .spawn_blocking_on(move || cells.retire(&module), &self.runtime);
    }
}

impl Node {
    pub(super) async fn register(
        &self,
        installed: InstalledApplication,
        candidate: bool,
    ) -> anyhow::Result<(PublishedRoute, RevisionRegistration)> {
        let (module, registration) = self
            .execution
            .restore_for_activation(&self.cfg.owner, installed, candidate)
            .await?;
        Ok((
            PublishedRoute::registered(
                registration.target().clone(),
                Registration {
                    cells: self.execution.clone(),
                    retirements: self.retirements.clone(),
                    runtime: tokio::runtime::Handle::current(),
                    module,
                },
            ),
            registration,
        ))
    }

    pub(super) async fn serve_activations(
        self: Arc<Self>,
        listener: UnixListener,
    ) -> anyhow::Result<()> {
        loop {
            let (mut stream, _) = tokio::select! {
                biased;
                () = self.background.cancelled() => return Ok(()),
                accepted = isoplane_ingress::http_server::retry_accept("deployment", || listener.accept()) => accepted,
            };
            let request = tokio::select! {
                () = self.background.cancelled() => return Ok(()),
                request = receive(&mut stream) => request,
            };
            let result = async {
                let activation = request?;
                let node = self.clone();
                let runtime = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || runtime.block_on(node.activate(activation)))
                    .await?
            }
            .await;
            if let Err(error) = &result {
                tracing::warn!(%error, "live deployment failed");
            }
            if let Err(error) = send(&mut stream, &result.map_err(|e| format!("{e:#}"))).await {
                tracing::warn!(%error, "could not acknowledge live deployment");
            }
        }
    }

    async fn activate(&self, activation: Activation) -> anyhow::Result<(bool, Option<String>)> {
        let Activation {
            owner,
            hosts,
            receipt,
        } = activation;
        anyhow::ensure!(
            owner == self.cfg.owner,
            "activation belongs to another owner"
        );
        // Validate this manifest against the running engine and host policy.
        // The route table separately validates hostnames against all live applications.
        let mut cfg = self.cfg.clone();
        cfg.apps = vec![AppConfig {
            manifest: receipt.manifest.clone(),
            hosts: hosts.clone(),
        }];
        cfg.application_settings.clear();
        cfg.validate()?;
        let store = InstalledApplications::open(&cfg.data_dir)?;
        if let Some(route) = hosts
            .first()
            .and_then(|host| self.routes.published(host))
            .filter(|route| route.app == receipt.manifest.name && route.version == receipt.version)
        {
            // The producer retries the same immutable publication if its acknowledgement was lost.
            let pending = self.routes.is_pending(&route.app);
            if !pending {
                store.confirm_selection(&owner, &receipt)?;
            }
            return Ok((pending, route.draining()));
        }
        let installed = store.candidate(receipt.clone())?;
        let select = store.prepare_selection(&owner, &receipt)?;
        let routes = Arc::downgrade(&self.routes);
        let execution = Arc::downgrade(&self.execution);
        let app = receipt.manifest.name.clone();
        let version = receipt.version.clone();
        let (route, mut registration) = self.register(installed, true).await?;
        let draining = self.routes.stage(route, &hosts, |previous| {
            if let Some(old) = previous {
                set_draining(&self.execution, old, true);
            }
            Ok::<_, anyhow::Error>(())
        })?;
        self.retirements.spawn(async move {
            let restored=registration.first_use().await;
            let commit=tokio::task::spawn_blocking(move || {
                let mut decision=SelectionDecision::Rejected;
                let result=routes.upgrade().and_then(|routes| routes.finish(&app,registration.id(),|| {
                    restored.context("first activation failed")?;
                    decision=match select() {
                        Err(error @ crate::installed::InstallError::Durability {..})=>{
                            tracing::error!(%app,%version,%error,"could not confirm selection durability");
                            SelectionDecision::VisibleUnconfirmed
                        }
                        Err(error)=>return Err(anyhow::Error::from(error)),
                        Ok(())=>SelectionDecision::Selected,
                    };
                    Ok(())
                }, |old| {
                    if let Some(cells)=execution.upgrade() {
                        set_draining(&cells,old,false);
                    }
                }));
                if restored.is_ok() {
                    if let Err(error)=registration.confirm(decision) {
                        tracing::error!(%app,%version,%error,"could not confirm first activation");
                    }
                }
                match result {
                    Some(Ok(()))=>tracing::info!(%app,%version,"first activation succeeded; selected deployment"),
                    Some(Err(error))=>tracing::error!(%app,%version,%error,"rollout failed; restored previous routes"),
                    None=>tracing::debug!(%app,%version,"activation superseded"),
                }
            }).await;
            if let Err(error)=commit {
                tracing::error!(%error,"activation task failed");
            }
        });
        Ok((true, draining))
    }
}

fn set_draining(cells: &NodeCells, route: &PublishedRoute, draining: bool) {
    let module = isoplane_contracts::identity::Revision::new(&route.app, &route.version);
    for cell in cells.cells() {
        cell.set_draining(&module, draining);
    }
}
