//! Local storage lends the operator address under an installation lock.
//! The daemon owns its socket until the last worker joins.
use super::{Activation, ActivationReply, ControlCause, ControlChannel, ControlError};
use isoplane_local::catalog::{DaemonLease, LiveHandoff, OperatorEndpoint};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

/// The supervisor keeps the socket identity and daemon lease even after intake stops.
pub(crate) struct OperatorBinding {
    identity: (u64, u64),
    daemon: DaemonLease,
}

impl OperatorBinding {
    pub(crate) fn bind(daemon: DaemonLease) -> Result<(Self, BoundSocket), ControlError> {
        Self::open(daemon).map_err(ControlError::Bind)
    }

    fn open(daemon: DaemonLease) -> io::Result<(Self, BoundSocket)> {
        let endpoint = daemon.operator();
        let path = endpoint.path()?;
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
            daemon,
        };
        listener.set_nonblocking(true)?;
        Ok((owner, BoundSocket(listener)))
    }
}

impl Drop for OperatorBinding {
    fn drop(&mut self) {
        let endpoint = self.daemon.operator();
        let Ok(path) = endpoint.path() else {
            return;
        };
        if fs::symlink_metadata(path).is_ok_and(|file| {
            file.file_type().is_socket() && (file.dev(), file.ino()) == self.identity
        }) {
            if let Err(error) = fs::remove_file(path) {
                tracing::warn!(%error,"could not remove the owned operator socket");
            }
        }
    }
}

const MAX_MESSAGE_BYTES: usize = 2 * isoplane_local::catalog::MAX_SELECTION_BYTES;
type Reply = Result<ActivationReply, String>;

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

async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T, ControlError> {
    fn read_error(error: io::Error) -> ControlError {
        match error.kind() {
            ErrorKind::UnexpectedEof => ControlError::InvalidFrame,
            _ => ControlCause::Transport(error).into(),
        }
    }

    let len = stream.read_u32().await.map_err(read_error)? as usize;
    if len == 0 || len > MAX_MESSAGE_BYTES {
        return Err(ControlError::InvalidFrame);
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await.map_err(read_error)?;
    serde_json::from_slice(&bytes).map_err(|_| ControlError::InvalidFrame)
}

fn authorize(stream: &UnixStream) -> Result<(), ControlError> {
    let credentials = stream.peer_cred().map_err(|_| ControlCause::Owner)?;
    if credentials.uid() != rustix::process::geteuid().as_raw() {
        return Err(ControlCause::Owner.into());
    }
    Ok(())
}

impl ControlChannel<LiveHandoff> {
    /// Only the verified live selection grants access to the client endpoint.
    pub fn client(handoff: LiveHandoff) -> Self {
        Self(handoff)
    }

    /// Consume one handoff, including its one permitted retry. Only the
    /// transport knows whether a complete frame may still be acted on.
    pub async fn activate(
        self,
        command: Activation,
        stop: &CancellationToken,
    ) -> Result<ActivationReply, ControlError> {
        let result = match frame(&command) {
            Ok(bytes) => exchange(self.0.operator(), &bytes, stop).await,
            Err(error) => Err(error),
        };
        if !matches!(result, Err(ControlError::Unconfirmed(_))) {
            self.0.resolved();
        }
        result
    }
}

async fn exchange(
    endpoint: OperatorEndpoint<'_>,
    bytes: &[u8],
    stop: &CancellationToken,
) -> Result<ActivationReply, ControlError> {
    let try_once = || async {
        let address = endpoint.path().map_err(ControlCause::Transport)?;
        // A partial frame cannot be dispatched. Once all bytes are
        // written a lost reply is ambiguous, including at shutdown.
        let mut stream = tokio::select! {
            biased;
            ()=stop.cancelled()=>return Err(ControlError::Shutdown),
            sent=send(address,bytes)=>sent?,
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

async fn send(address: &Path, bytes: &[u8]) -> Result<UnixStream, ControlError> {
    let mut stream = UnixStream::connect(address)
        .await
        .map_err(ControlCause::Transport)?;
    authorize(&stream)?;
    stream
        .write_all(bytes)
        .await
        .map_err(ControlCause::Transport)?;
    Ok(stream)
}

/// Binding runs on a blocking worker. Attach this listener to the
/// async runtime before restoring the installation or opening admission.
pub(crate) struct BoundSocket(std::os::unix::net::UnixListener);

impl BoundSocket {
    pub(crate) fn attach(self) -> Result<OperatorSocket, ControlError> {
        tokio::net::UnixListener::from_std(self.0)
            .map(OperatorSocket)
            .map_err(ControlError::Bind)
    }
}

/// A ready, installation-owned acceptor. Path cleanup stays with
/// OperatorBinding until the last worker has joined.
pub struct OperatorSocket(tokio::net::UnixListener);

impl OperatorSocket {
    async fn accept(&self) -> UnixStream {
        loop {
            let (stream, _) =
                isoplane_ingress::http_server::retry_accept("deployment", || self.0.accept()).await;
            match authorize(&stream) {
                Ok(()) => return stream,
                Err(error) => tracing::warn!(%error,"refused unauthorized activation peer"),
            }
        }
    }

    /// Cancellation stops intake. Each frame, including a rejected frame,
    /// carries one reply on the original connection.
    pub(super) async fn command(
        &self,
        stop: &CancellationToken,
    ) -> Option<(Result<Activation, ControlError>, Acknowledgement)> {
        let mut stream = tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            stream = self.accept() => stream,
        };
        let frame = tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            result = receive(&mut stream) => result,
        };
        Some((frame, Acknowledgement(stream)))
    }
}

pub(super) struct Acknowledgement(UnixStream);

impl Acknowledgement {
    pub(super) async fn send(mut self, reply: Reply) -> Result<(), ControlError> {
        self.0
            .write_all(&frame(&reply)?)
            .await
            .map_err(|e| ControlCause::Transport(e).into())
    }
}

#[cfg(test)]
mod tests;
