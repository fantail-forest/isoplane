//! Nonblocking operations issued by the platform. Only connection setup,
//! name resolution and readiness waits run on the reactor. Data is never
//! queued for a second write by the host.
use super::{
    lookup::Lookup,
    tcp::TcpSocket,
    transfer::{Input, Output},
    OutboundConnections,
};
use crate::wasm_sandbox::{api::NativeIo, resources::GuestResourceTable};
use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, Error, KeepAliveChange, ResourceHandle, Response, SocketBuffer,
};
use std::net::{Shutdown, SocketAddr};

/// A typed operation on an instance's network resources.
#[derive(Debug)]
pub enum SocketOperation {
    /// Read or set TCP_NODELAY; a pre-connect setting applies before application I/O.
    NoDelay {
        /// Instance-owned TCP socket.
        socket: ResourceHandle,
        /// New setting, or None to read the current setting.
        enabled: Option<bool>,
    },
    /// Read TCP keep-alive, after making one change if given. The host may
    /// clamp a requested timing; a pre-connect setting applies when the
    /// socket connects.
    KeepAlive {
        /// Instance-owned TCP socket.
        socket: ResourceHandle,
        /// Setting to change, or None to read the current settings.
        change: Option<KeepAliveChange>,
    },
    /// Read the size of one of a socket's kernel buffers, after setting it
    /// if a size is given. The host may clamp a requested size; a
    /// pre-connect size applies when the socket connects.
    BufferSize {
        /// Instance-owned TCP socket.
        socket: ResourceHandle,
        /// The buffer to size.
        buffer: SocketBuffer,
        /// Size to set, or None to read the current size.
        requested: Option<ByteCount>,
    },
    /// Resolve a name using the host's configured DNS service.
    Resolve {
        /// Instance network capability.
        network: ResourceHandle,
        /// DNS name to authorize and resolve.
        name: String,
    },
    /// Take the next address from a completed lookup.
    NextAddress(ResourceHandle),
    /// Create an unconnected TCP resource.
    CreateTcp(AddressFamily),
    /// Start an authorized connection on the host reactor.
    Connect {
        /// Socket receiving the connection.
        socket: ResourceHandle,
        /// Network capability established by the host.
        network: ResourceHandle,
        /// Exact address to authorize and connect.
        destination: SocketAddr,
    },
    /// Obtain stream handles after a connection finishes.
    FinishConnect(ResourceHandle),
    /// Read currently available input, returning an empty chunk while pending.
    Read {
        /// Owned input stream.
        stream: ResourceHandle,
        /// Maximum bytes to return.
        length: ByteCount,
    },
    /// Send currently writable bytes, preserving POSIX partial-write semantics.
    TrySend {
        /// Pollables collected from the libc descriptor through its public poll interface.
        pollables: Vec<ResourceHandle>,
        /// Bytes offered to the host socket.
        bytes: Vec<u8>,
    },
    /// Read the actual local or remote endpoint of a connected socket.
    SocketAddress {
        /// Owned socket.
        socket: ResourceHandle,
        /// Select the remote endpoint when true.
        peer: bool,
    },
    /// Shut down one or both directions of a connected socket.
    Shutdown {
        /// Owned socket.
        socket: ResourceHandle,
        /// Directions closed by the caller.
        how: Shutdown,
    },
}

impl OutboundConnections {
    pub(in crate::wasm_sandbox) fn operate(
        table: &GuestResourceTable,
        request: SocketOperation,
        owner: NativeIo<'_>,
    ) -> Result<Response, Error> {
        table.with_handles(
            owner.connection.instance(),
            request.target(),
            |mut handles| match request {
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
                    match handles.borrow::<Input>(stream)?.try_read(length, owner) {
                        Ok(response) => Ok(response),
                        Err(error) => {
                            tracing::warn!(%error,"native stream read failed");
                            handles.stream_error(error)
                        }
                    }
                }
                SocketOperation::TrySend { pollables, bytes } => handles
                    .output::<Output>(&pollables)?
                    .try_send(&bytes, owner),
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
            },
        )
    }
}

impl SocketOperation {
    fn target(&self) -> Option<ResourceHandle> {
        match self {
            Self::NoDelay { socket, .. }
            | Self::KeepAlive { socket, .. }
            | Self::BufferSize { socket, .. }
            | Self::Connect { socket, .. }
            | Self::SocketAddress { socket, .. }
            | Self::Shutdown { socket, .. } => Some(*socket),
            Self::CreateTcp(_) => None,
            Self::Resolve { network, .. } => Some(*network),
            Self::Read { stream, .. } => Some(*stream),
            Self::TrySend { pollables, .. } => pollables.first().copied(),
            Self::NextAddress(handle) | Self::FinishConnect(handle) => Some(*handle),
        }
    }
}
