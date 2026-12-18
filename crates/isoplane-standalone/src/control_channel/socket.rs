//! The directory handle keeps the short Linux address valid across
//! rename. Socket cleanup is subordinate to daemon ownership.
use super::{Activation, ActivationReply, ControlCause, ControlChannel, ControlError};
use isoplane_local::catalog::{DaemonLease, OperatorDirectory};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

struct Address {
    _root: File,
    path: PathBuf,
}

impl Address {
    fn open(operator: &OperatorDirectory<'_>) -> io::Result<Self> {
        let (_root, directory) = operator.open()?;
        #[cfg(target_os = "linux")]
        let path = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!(
                "/proc/self/fd/{}/deploy.sock",
                directory.as_raw_fd()
            ))
        };
        #[cfg(not(target_os = "linux"))]
        let path = _root.join("deploy.sock");
        Ok(Self {
            _root: directory,
            path,
        })
    }
}

/// The supervisor keeps the path and daemon lease even after intake stops.
pub(crate) struct OperatorBinding {
    address: Address,
    identity: (u64, u64),
    daemon: DaemonLease,
}

impl OperatorBinding {
    pub(crate) fn bind(
        daemon: DaemonLease,
    ) -> Result<(Self, std::os::unix::net::UnixListener), ControlError> {
        Self::open(daemon).map_err(ControlError::Bind)
    }

    fn open(daemon: DaemonLease) -> io::Result<(Self, std::os::unix::net::UnixListener)> {
        let address = Address::open(&daemon.operator())?;
        let path = &address.path;
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "deploy.sock already exists and is not a socket",
                ))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        let metadata = fs::symlink_metadata(path)?;
        let owner = Self {
            identity: (metadata.dev(), metadata.ino()),
            address,
            daemon,
        };
        listener.set_nonblocking(true)?;
        Ok((owner, listener))
    }
}

impl Drop for OperatorBinding {
    fn drop(&mut self) {
        if self.daemon.operator().open().is_err() {
            return;
        }
        let path = &self.address.path;
        if fs::symlink_metadata(path).is_ok_and(|file| {
            file.file_type().is_socket() && (file.dev(), file.ino()) == self.identity
        }) {
            if let Err(error) = fs::remove_file(path) {
                tracing::warn!(%error,"could not remove the owned operator socket");
            }
        }
    }
}

pub(super) const MAX_MESSAGE_BYTES: usize = 2 * isoplane_local::catalog::MAX_SELECTION_BYTES;
pub(super) type Reply = Result<ActivationReply, String>;

/// Preserve the existing tuple-shaped success reply.
fn frame(value: &impl Serialize) -> Result<Vec<u8>, ControlError> {
    let mut bytes = vec![0; 4];
    serde_json::to_writer(&mut bytes, value).map_err(|_| ControlError::InvalidFrame)?;
    let len = bytes.len() - 4;
    if len > MAX_MESSAGE_BYTES {
        return Err(ControlError::InvalidFrame);
    }
    bytes[..4].copy_from_slice(
        &u32::try_from(len)
            .map_err(|_| ControlError::InvalidFrame)?
            .to_be_bytes(),
    );
    Ok(bytes)
}

pub(super) async fn send_reply(stream: &mut UnixStream, reply: &Reply) -> Result<(), ControlError> {
    stream
        .write_all(&frame(reply)?)
        .await
        .map_err(|e| ControlCause::Transport(e).into())
}

pub(super) async fn receive<T: DeserializeOwned>(
    stream: &mut UnixStream,
) -> Result<T, ControlError> {
    let len = stream.read_u32().await.map_err(ControlCause::Transport)? as usize;
    if len == 0 || len > MAX_MESSAGE_BYTES {
        return Err(ControlError::InvalidFrame);
    }
    let mut bytes = vec![0; len];
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| ControlError::InvalidFrame)?;
    serde_json::from_slice(&bytes).map_err(|_| ControlError::InvalidFrame)
}

pub(super) fn authorize(stream: &UnixStream) -> Result<(), ControlError> {
    let credentials = stream.peer_cred().map_err(|_| ControlCause::Owner)?;
    if credentials.uid() != rustix::process::geteuid().as_raw() {
        return Err(ControlCause::Owner.into());
    }
    Ok(())
}

/// Operator client borrowing one deployment's directory authority.
pub struct Client<'a> {
    root: OperatorDirectory<'a>,
}

impl<'a> ControlChannel<Client<'a>> {
    /// Use the installation endpoint for this lease only.
    pub fn client(root: OperatorDirectory<'a>) -> Self {
        Self(Client { root })
    }

    /// Send one request and retry a failed exchange at most once with the same frame. A
    /// lost acknowledgement after sending remains unconfirmed unless a definite reply
    /// follows.
    pub async fn activate(
        &self,
        command: Activation,
        stop: &CancellationToken,
    ) -> Result<ActivationReply, ControlError> {
        self.exchange(&frame(&command)?, stop).await
    }

    async fn exchange(
        &self,
        bytes: &[u8],
        stop: &CancellationToken,
    ) -> Result<ActivationReply, ControlError> {
        let try_once = || async {
            let address = Address::open(&self.0.root).map_err(ControlCause::Transport)?;
            // A partial frame cannot be dispatched. Once all bytes are
            // written a lost reply is ambiguous, including at shutdown.
            let mut stream = tokio::select! {
                biased;
                ()=stop.cancelled()=>return Err(ControlError::Shutdown),
                sent=send(&address,bytes)=>sent?,
            };
            tokio::select! {
                biased;
                result=receive::<Reply>(&mut stream)=>result,
                ()=stop.cancelled()=>Err(ControlError::Shutdown),
            }
            .map_err(|error| ControlError::Unconfirmed(Box::new(error)))
        };
        let reply = match try_once().await {
            Ok(reply) => reply,
            Err(ControlError::Shutdown) => return Err(ControlError::Shutdown),
            Err(first) => {
                tracing::debug!(%first,"retrying activation on a fresh connection");
                match try_once().await {
                    Ok(reply) => reply,
                    Err(_) if matches!(first, ControlError::Unconfirmed(_)) => return Err(first),
                    Err(error) => return Err(error),
                }
            }
        };
        reply.map_err(|reason| ControlCause::Remote(reason).into())
    }
}

async fn send(address: &Address, bytes: &[u8]) -> Result<UnixStream, ControlError> {
    let mut stream = UnixStream::connect(&address.path)
        .await
        .map_err(ControlCause::Transport)?;
    authorize(&stream)?;
    stream
        .write_all(bytes)
        .await
        .map_err(ControlCause::Transport)?;
    Ok(stream)
}

/// A ready, installation-owned acceptor. Path cleanup stays with
/// OperatorBinding until the last worker has joined.
pub struct OperatorSocket(tokio::net::UnixListener);
impl OperatorSocket {
    pub(crate) fn attach(listener: std::os::unix::net::UnixListener) -> Result<Self, ControlError> {
        tokio::net::UnixListener::from_std(listener)
            .map(Self)
            .map_err(ControlError::Bind)
    }

    pub(super) async fn accept(&self) -> io::Result<UnixStream> {
        self.0.accept().await.map(|(stream, _)| stream)
    }
}

#[cfg(test)]
mod tests;
