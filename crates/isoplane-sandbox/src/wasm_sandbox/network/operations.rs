//! Nonblocking operations issued by the platform. Only connection setup,
//! name resolution and readiness waits run on the reactor. Data is never
//! queued for a second write by the host.
use super::{
    lookup::Lookup,
    tcp::TcpSocket,
    transfer::{Input, Output},
    ConnectionOwner, ConnectionPermit, OutboundConnections,
};
use crate::wasm_sandbox::{api::ResourceOwner, resources::HandleAccess};
use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, Error, KeepAliveChange, ResourceHandle, Response, SocketBuffer,
};
use std::net::{Shutdown, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpStream;

pub(in crate::wasm_sandbox) enum SocketOperation {
    Resolve {
        network: ResourceHandle,
        name: String,
    },
    NextAddress(ResourceHandle),
    CreateTcp(AddressFamily),
    Connect {
        socket: ResourceHandle,
        network: ResourceHandle,
        destination: SocketAddr,
    },
    FinishConnect(ResourceHandle),
    Read {
        stream: ResourceHandle,
        length: ByteCount,
    },
    TrySend {
        pollables: Vec<ResourceHandle>,
        bytes: Vec<u8>,
    },
    SocketAddress {
        socket: ResourceHandle,
        peer: bool,
    },
    NoDelay {
        socket: ResourceHandle,
        enabled: Option<bool>,
    },
    KeepAlive {
        socket: ResourceHandle,
        change: Option<KeepAliveChange>,
    },
    BufferSize {
        socket: ResourceHandle,
        buffer: SocketBuffer,
        requested: Option<ByteCount>,
    },
    Shutdown {
        socket: ResourceHandle,
        how: Shutdown,
    },
}

impl OutboundConnections {
    pub(super) async fn open_tcp(
        self: &Arc<Self>,
        lifetime: &super::NetworkLifetime,
        owner: ConnectionOwner,
        destination: SocketAddr,
    ) -> Result<(Arc<TcpStream>, ConnectionPermit), Error> {
        let attempt = lifetime.guard(self.begin_connect(owner)).await??;
        let stream = lifetime.guard(attempt.connect(destination)).await??;
        Ok((Arc::new(stream), attempt.established()))
    }

    pub(in crate::wasm_sandbox) fn operate(
        mut handles: HandleAccess<'_>,
        request: SocketOperation,
        owner: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        match request {
            SocketOperation::Resolve { network, name } => {
                handles.require_network(network)?;
                handles
                    .launch(|limit| Lookup::start(name, limit, owner))
                    .map(Response::Handle)
            }
            SocketOperation::NextAddress(id) => {
                let next = handles.borrow::<Lookup>(id)?.peek()?;
                if let Some(ip) = next {
                    handles.remember(ip)?;
                    handles.borrow::<Lookup>(id)?.advance();
                }
                Ok(Response::Address(next))
            }
            SocketOperation::CreateTcp(family) => handles
                .launch(|_| Ok(TcpSocket::new(family)))
                .map(Response::Handle),
            SocketOperation::Connect {
                socket,
                network,
                destination,
            } => {
                handles.require_network(network)?;
                let yielded = handles.was_yielded(destination.ip());
                handles
                    .borrow::<TcpSocket>(socket)?
                    .connect(owner, destination, yielded)?;
                Ok(Response::Done)
            }
            SocketOperation::FinishConnect(socket) => {
                let (input, output) = handles.borrow::<TcpSocket>(socket)?.streams()?;
                let result = handles.streams(socket, input, output)?;
                handles.borrow::<TcpSocket>(socket)?.mark_streams_taken();
                Ok(result)
            }
            SocketOperation::Read { stream, length } => {
                match handles.borrow::<Input>(stream)?.read(length, owner) {
                    Ok(response) => Ok(response),
                    Err(error) => {
                        tracing::warn!(%error,"native stream read failed");
                        handles.stream_error(error)
                    }
                }
            }
            SocketOperation::TrySend { pollables, bytes } => {
                handles.output::<Output>(&pollables)?.send(&bytes, owner)
            }
            SocketOperation::NoDelay { socket, enabled } => handles
                .borrow::<TcpSocket>(socket)?
                .no_delay(enabled)
                .map(Response::NoDelay),
            SocketOperation::KeepAlive { socket, change } => handles
                .borrow::<TcpSocket>(socket)?
                .keep_alive(change)
                .map(Response::KeepAlive),
            SocketOperation::BufferSize {
                socket,
                buffer,
                requested,
            } => handles
                .borrow::<TcpSocket>(socket)?
                .buffer_size(buffer, requested)
                .map(Response::BufferSize),
            SocketOperation::SocketAddress { socket, peer } => handles
                .borrow::<TcpSocket>(socket)?
                .address(peer)
                .map(Response::SocketAddress),
            SocketOperation::Shutdown { socket, how } => {
                handles.borrow::<TcpSocket>(socket)?.shutdown(how)?;
                Ok(Response::Done)
            }
        }
    }
}
