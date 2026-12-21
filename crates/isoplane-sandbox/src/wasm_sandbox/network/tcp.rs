//! Host TCP state. A socket cannot change identity or start a second
//! connection, even after the first attempt has failed.
use super::{
    buffer_sizes, keep_alive,
    transfer::{Input, Output},
    ConnectionOwner, ConnectionPermit, OutboundConnections, Reach,
};
use crate::wasm_sandbox::{
    api::{OperationKind, ReactorWork, ResourceOwner},
    resources::Readiness,
};
use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, Error, KeepAlive, KeepAliveChange, ResourceKind, SocketBuffer,
};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpStream;

/// A successful connection owns exactly one charge. The endpoint can
/// lend readiness tasks the stream without giving them the permit.
struct SocketHandle {
    stream: Arc<TcpStream>,
    _permit: ConnectionPermit,
}

impl OutboundConnections {
    async fn connect(
        &self,
        owner: ConnectionOwner,
        destination: SocketAddr,
    ) -> Result<SocketHandle, super::NetworkError> {
        let attempt = self.begin_connect(owner).await?;
        let stream = attempt.connect(destination).await?;
        Ok(SocketHandle {
            stream: Arc::new(stream),
            _permit: attempt.established(),
        })
    }
}

enum Phase {
    New,
    Opening,
    Connected(SocketHandle),
    Failed(Error),
    Closed,
}

#[derive(Default)]
struct Options {
    no_delay: bool,
    keep_alive: keep_alive::Settings,
    buffers: buffer_sizes::Settings,
}

impl Options {
    fn apply(&self, stream: &TcpStream) -> Result<(), Error> {
        stream.set_nodelay(self.no_delay)?;
        self.keep_alive.apply(stream)?;
        self.buffers.apply(stream)?;
        Ok(())
    }
}

struct State {
    phase: Phase,
    options: Options,
}

/// The two directions share one transport. Closing the parent revokes
/// this state even if a late readiness task still owns a stream reference.
#[derive(Clone)]
pub(super) struct Endpoint(Arc<Mutex<State>>);

impl Endpoint {
    fn new(phase: Phase) -> Self {
        Self(Arc::new(Mutex::new(State {
            phase,
            options: Options::default(),
        })))
    }

    #[cfg(feature = "test-util")]
    pub(super) fn connected(stream: Arc<TcpStream>, permit: ConnectionPermit) -> Self {
        Self::new(Phase::Connected(SocketHandle {
            stream,
            _permit: permit,
        }))
    }

    pub(super) fn stream(&self) -> Result<Arc<TcpStream>, Error> {
        match &self.0.lock().phase {
            Phase::Connected(SocketHandle { stream, .. }) => Ok(stream.clone()),
            Phase::Failed(error) => Err(error.clone()),
            Phase::New => Err(Error::InvalidState("connect has not started")),
            Phase::Opening => Err(Error::WouldBlock),
            Phase::Closed => Err(Error::InvalidState("socket disposed")),
        }
    }

    fn complete(&self, launched: Result<SocketHandle, Error>) -> bool {
        let mut state = self.0.lock();
        if !matches!(state.phase, Phase::Opening) {
            return false;
        }
        state.phase = match launched.and_then(|socket| {
            state.options.apply(&socket.stream)?;
            Ok(Phase::Connected(socket))
        }) {
            Ok(connected) => connected,
            Err(error) => Phase::Failed(error),
        };
        true
    }
}

pub(super) struct TcpSocket {
    family: AddressFamily,
    endpoint: Endpoint,
    streams_taken: bool,
    deferred: Option<SocketAddr>,
    attempt: Option<ReactorWork>,
}

impl Drop for TcpSocket {
    fn drop(&mut self) {
        self.endpoint.0.lock().phase = Phase::Closed;
    }
}

impl TcpSocket {
    pub(super) fn new(family: AddressFamily) -> Self {
        Self::from_endpoint(family, Endpoint::new(Phase::New))
    }

    pub(super) fn from_endpoint(family: AddressFamily, endpoint: Endpoint) -> Self {
        Self {
            family,
            endpoint,
            streams_taken: false,
            deferred: None,
            attempt: None,
        }
    }

    pub(super) fn connect(
        &mut self,
        bindings: &dyn ResourceOwner,
        destination: SocketAddr,
        yielded: bool,
    ) -> Result<(), Error> {
        if !matches!(self.endpoint.0.lock().phase, Phase::New) {
            return Err(Error::InvalidState("connect already started"));
        }
        if !matches!(
            (self.family, destination),
            (AddressFamily::V4, SocketAddr::V4(_)) | (AddressFamily::V6, SocketAddr::V6(_))
        ) {
            return Err(Error::InvalidState(
                "address family differs from socket family",
            ));
        }
        let runtime = bindings
            .runtime()
            .ok_or(Error::Unsupported("outbound connect without reactor"))?;
        let reach = bindings.reach();
        runtime
            .connections()
            .check_socket(
                destination,
                Reach {
                    allowlist: if yielded { None } else { reach.allowlist },
                    exceptions: reach.exceptions,
                },
            )
            .map_err(|reason| Error::Denied(reason.to_string()))?;
        self.deferred = Some(destination);
        self.endpoint.0.lock().phase = Phase::Opening;
        if let Err(error) = self.arm(bindings) {
            self.deferred = None;
            self.endpoint.0.lock().phase = Phase::Failed(error.clone());
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn streams(&self) -> Result<(Input, Output), Error> {
        self.endpoint.stream()?;
        if self.streams_taken {
            return Err(Error::InvalidState("connected streams already acquired"));
        }
        Ok((
            Input::new(self.endpoint.clone()),
            Output::new(self.endpoint.clone()),
        ))
    }

    pub(super) fn mark_streams_taken(&mut self) {
        self.streams_taken = true;
    }

    pub(super) fn address(&self, peer: bool) -> Result<SocketAddr, Error> {
        let stream = self.endpoint.stream()?;
        let address = if peer {
            stream.peer_addr()
        } else {
            stream.local_addr()
        }?;
        Ok(match (self.family, address) {
            (AddressFamily::V6, SocketAddr::V4(address)) => {
                SocketAddr::new(address.ip().to_ipv6_mapped().into(), address.port())
            }
            _ => address,
        })
    }

    pub(super) fn shutdown(&self, how: std::net::Shutdown) -> Result<(), Error> {
        socket2::SockRef::from(self.endpoint.stream()?.as_ref()).shutdown(how)?;
        Ok(())
    }

    pub(super) fn no_delay(&self, enabled: Option<bool>) -> Result<bool, Error> {
        let mut state = self.endpoint.0.lock();
        if let Phase::Connected(SocketHandle { stream, .. }) = &state.phase {
            if let Some(value) = enabled {
                stream.set_nodelay(value)?;
            }
            return stream.nodelay().map_err(Error::from);
        }
        if let Some(enabled) = enabled {
            state.options.no_delay = enabled;
        }
        Ok(state.options.no_delay)
    }

    pub(super) fn keep_alive(&self, change: Option<KeepAliveChange>) -> Result<KeepAlive, Error> {
        let mut state = self.endpoint.0.lock();
        if let Some(change) = change {
            let next = state.options.keep_alive.with(change)?;
            if let Phase::Connected(SocketHandle { stream, .. }) = &state.phase {
                next.apply(stream)?;
            }
            state.options.keep_alive = next;
        }
        Ok(state.options.keep_alive.effective())
    }

    pub(super) fn buffer_size(
        &self,
        buffer: SocketBuffer,
        requested: Option<ByteCount>,
    ) -> Result<ByteCount, Error> {
        let mut state = self.endpoint.0.lock();
        if let Some(requested) = requested {
            let next = state.options.buffers.with(buffer, requested)?;
            if let Phase::Connected(SocketHandle { stream, .. }) = &state.phase {
                next.apply(stream)?;
            }
            state.options.buffers = next;
        }
        Ok(state.options.buffers.effective(buffer))
    }
}

impl Readiness for TcpSocket {
    fn kind(&self) -> ResourceKind {
        ResourceKind::Tcp
    }

    fn ready(&self) -> Result<bool, Error> {
        Ok(matches!(
            self.endpoint.0.lock().phase,
            Phase::Connected(_) | Phase::Failed(_)
        ))
    }

    fn arm(&mut self, bindings: &dyn ResourceOwner) -> Result<(), Error> {
        let Some(destination) = self.deferred else {
            return Ok(());
        };
        let owner = bindings.connection_owner().map_err(Error::from)?;
        let runtime = bindings
            .runtime()
            .ok_or(Error::Unsupported("outbound connect without reactor"))?;
        let context = runtime.connections().clone();
        let endpoint = self.endpoint.clone();
        let registration = ReactorWork::launch(&runtime, OperationKind::Socket, async move {
            let opened = context
                .connect(owner, destination)
                .await
                .map_err(Error::from);
            if let Err(error) = &opened {
                tracing::warn!(%destination,%error,"outbound TCP connect failed");
            }
            endpoint.complete(opened)
        })?;
        if registration.is_some() {
            self.deferred = None;
            self.attempt = registration;
        }
        Ok(())
    }
}
