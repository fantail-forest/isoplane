//! Nonblocking directional I/O. An armed readiness wake carries no bytes and
//! holds no connection permit. Every operation rechecks the socket on use.
use super::tcp::Endpoint;
use crate::wasm_sandbox::{
    api::{OperationKind, ReactorWork, ResourceOwner},
    resources::Readiness,
};
use isoplane_contracts::guest::native_io::{ByteCount, Error, ResourceKind, Response};
use tokio::io::Interest;
use tracing::Instrument;

struct Direction {
    endpoint: Endpoint,
    interest: Interest,
    wake: Option<ReactorWork>,
}

impl Direction {
    fn ready(&self) -> Result<bool, Error> {
        let stream = self.endpoint.stream()?;
        match stream.try_io(self.interest, || Ok(())) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn arm(&mut self, owner: &dyn ResourceOwner) -> Result<(), Error> {
        if self.wake.as_ref().is_some_and(ReactorWork::is_pending) {
            return Ok(());
        }
        let stream = self.endpoint.stream()?;
        let interest = self.interest;
        let runtime = owner
            .runtime()
            .ok_or(Error::Unsupported("stream operation without reactor"))?;
        let span = tracing::info_span!("native_readiness", tenant=%owner.tenant(), instance=%owner.instance());
        let lifetime = runtime.connections().lifetime().clone();
        self.wake = ReactorWork::launch(
            &runtime,
            OperationKind::RearmablePoll,
            isoplane_contracts::guest::native_io::canonical::SOCKET_IMPORT,
            async move {
                if let Err(error) = lifetime
                    .guard(stream.ready(interest))
                    .await
                    .and_then(|result| result.map_err(super::NetworkError::from))
                {
                    tracing::warn!(%error, "native readiness failed");
                }
                true
            }
            .instrument(span),
        )?;
        Ok(())
    }
}

pub struct Input(Direction);
pub struct Output(Direction);

impl Input {
    pub(super) fn new(endpoint: Endpoint) -> Self {
        Self(Direction {
            endpoint,
            interest: Interest::READABLE,
            wake: None,
        })
    }

    #[cfg(feature = "test-util")]
    pub fn watcher(&self) -> Option<tokio::task::AbortHandle> {
        self.0.wake.as_ref().map(ReactorWork::task)
    }

    pub fn read(
        &mut self,
        length: ByteCount,
        owner: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        let stream = self.0.endpoint.stream()?;
        let length = usize::try_from(length.0)
            .unwrap_or(usize::MAX)
            .min(isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES);
        if length == 0 {
            return Ok(Response::Bytes(Vec::new()));
        }
        let mut bytes = vec![0; length];
        match stream.try_read(&mut bytes) {
            Ok(0) => Ok(Response::Closed),
            Ok(count) => {
                bytes.truncate(count);
                Ok(Response::Bytes(bytes))
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.arm(owner)?;
                Ok(Response::Bytes(Vec::new()))
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl Readiness for Input {
    fn kind(&self) -> ResourceKind {
        ResourceKind::Input
    }
    fn ready(&self) -> Result<bool, Error> {
        self.0.ready()
    }
    fn arm(&mut self, owner: &dyn ResourceOwner) -> Result<(), Error> {
        self.0.arm(owner)
    }
}

impl Output {
    pub(super) fn new(endpoint: Endpoint) -> Self {
        Self(Direction {
            endpoint,
            interest: Interest::WRITABLE,
            wake: None,
        })
    }

    #[cfg(feature = "test-util")]
    pub fn watcher(&self) -> Option<tokio::task::AbortHandle> {
        self.0.wake.as_ref().map(ReactorWork::task)
    }

    pub fn send(&mut self, bytes: &[u8], owner: &dyn ResourceOwner) -> Result<Response, Error> {
        let stream = self.0.endpoint.stream()?;
        match stream.try_write(bytes) {
            Ok(count) => Ok(Response::Capacity(ByteCount(count as u64))),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.arm(owner)?;
                Err(Error::WouldBlock)
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl Readiness for Output {
    fn kind(&self) -> ResourceKind {
        ResourceKind::Output
    }
    fn ready(&self) -> Result<bool, Error> {
        self.0.ready()
    }
    fn arm(&mut self, owner: &dyn ResourceOwner) -> Result<(), Error> {
        self.0.arm(owner)
    }
}
