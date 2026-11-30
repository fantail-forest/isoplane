use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use isoplane_abi::host::{CodeTier, RouteTarget};
use isoplane_proxy::routes::{PublishedRoute, RouteResolver};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use crate::config::{AppConfig, NodeConfig};
use crate::deploy::PreparedReceipt;
use crate::execution::NodeCells;
use crate::installed::{InstalledApplication, InstalledApplications};
use crate::node::Node;

#[derive(Deserialize, Serialize)]
struct Activation {
    owner: String,
    hosts: Vec<String>,
    receipt: PreparedReceipt,
}

type Reply = Result<Option<String>, String>;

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
    receipt: PreparedReceipt,
) -> anyhow::Result<Option<String>> {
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
    module: isoplane_host::ModuleId,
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
    ) -> anyhow::Result<PublishedRoute> {
        let module = self
            .execution
            .restore_application(&self.cfg.owner, installed)
            .await?;
        let target = RouteTarget {
            tenant: self.cfg.owner.clone(),
            app: module.app.clone(),
            version: module.version.clone(),
            tier: CodeTier::Optimized,
        };
        Ok(PublishedRoute::registered(
            target,
            Registration {
                cells: self.execution.clone(),
                retirements: self.retirements.clone(),
                runtime: tokio::runtime::Handle::current(),
                module,
            },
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
                accepted = listener.accept() => accepted?,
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

    async fn activate(&self, activation: Activation) -> anyhow::Result<Option<String>> {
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
            .and_then(|host| self.routes.resolve(host, "/"))
            .filter(|route| route.app == receipt.manifest.name && route.version == receipt.version)
        {
            // The producer retries the same immutable publication if its acknowledgement was lost.
            store.confirm_selection(&owner, &receipt)?;
            return Ok(route.draining());
        }
        let installed = store.candidate(receipt.clone())?;
        let route = self.register(installed).await.map_err(|error| {
            if error.is::<isoplane_engine::PoolConcurrencyLimitError>() {
                error.context(concat!(
                    "live activation needs spare engine capacity. To replace an app, stop the daemon, ",
                    "deploy the replacement offline, then start the daemon. To resize the pool, stop ",
                    "the daemon, raise the exhausted limit in [engine], and redeploy every configured ",
                    "app with the new settings before starting the daemon"
                ))
            } else {
                error
            }
        })?;
        let mut durability = None;
        let draining = self.routes.publish(route, &hosts, || {
            match store.select_receipt(&owner, &receipt) {
                Ok(()) => {}
                Err(error @ crate::installed::InstallError::Durability { .. }) => {
                    durability = Some(error)
                }
                Err(error) => return Err(error.into()),
            }
            Ok::<_, anyhow::Error>(())
        })?;
        tracing::info!(app = %receipt.manifest.name, version = %receipt.version, ?draining, "activated deployment");
        if let Some(error) = durability {
            return Err(error.into());
        }
        Ok(draining)
    }
}
