//! Guest resource and operation values for native I/O.

use std::net::SocketAddr;

pub use isoplane_contracts::guest::native_io::{
    canonical, network_error, AddressFamily, ByteCount, DnsFailure, DurationNanos, Error,
    KeepAlive, KeepAliveChange, PreparedResources, PreparedTimer, ProbeCount, ResourceHandle,
    ResourceKind, Response, SocketBuffer, MAX_TIMERS,
};

/// A nonblocking operation on resources owned by the current guest instance.
#[derive(Debug)]
pub enum Request {
    /// Read or set TCP_NODELAY. A pre-connect setting applies before application I/O.
    NoDelay {
        /// Instance-owned TCP socket.
        socket: ResourceHandle,
        /// New setting, or None to read the current setting.
        enabled: Option<bool>,
    },
    /// Read TCP keep-alive, after making one change if given. The host may
    /// clamp a requested timing. A pre-connect setting applies when the
    /// socket connects.
    KeepAlive {
        /// Instance-owned TCP socket.
        socket: ResourceHandle,
        /// Setting to change, or None to read the current settings.
        change: Option<KeepAliveChange>,
    },
    /// Read the size of one of a socket's kernel buffers, after setting it
    /// if a size is given. The host may clamp a requested size. A
    /// pre-connect size applies when the socket connects.
    BufferSize {
        /// Instance-owned TCP socket.
        socket: ResourceHandle,
        /// The buffer to size.
        buffer: SocketBuffer,
        /// Size to set, or None to read the current size.
        requested: Option<ByteCount>,
    },
    /// Acquire the instance's network capability handle.
    Network,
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
    /// Inspect the message on an owned stream failure.
    ErrorMessage(ResourceHandle),
    /// Inspect the network error code of an owned stream failure.
    ErrorCode(ResourceHandle),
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
        how: std::net::Shutdown,
    },
    /// Subscribe to readiness of a socket or stream.
    Subscribe(ResourceHandle),
    /// Create a monotonic deadline pollable.
    Timer(DurationNanos),
    /// Inspect readiness without waiting on the guest stack.
    Ready(ResourceHandle),
    /// Return indexes of ready pollables, arranging a host wake for pending ones.
    Poll(Vec<ResourceHandle>),
    /// Release the resource and cancel work that it owns.
    Drop {
        /// Resource being released.
        handle: ResourceHandle,
        /// Type established by the canonical destructor.
        kind: ResourceKind,
    },
}
