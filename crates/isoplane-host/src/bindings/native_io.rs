mod addresses;
mod buffer_sizes;
mod keep_alive;
mod streams;

use addresses::Addresses;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use streams::{Input, Output};

use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, Error, KeepAlive, KeepAliveChange, Request, ResourceHandle,
    ResourceKind, Response, SocketBuffer,
};
use isoplane_contracts::guest::result::ResultRecord;
use parking_lot::Mutex;
use tokio::net::TcpStream;

#[cfg(test)]
use super::CellBindings;
mod context;
#[cfg(test)]
use crate::futures::FutureTable;
#[cfg(test)]
use crate::InstanceId;
use isoplane_sandbox::wasm_sandbox::api::{
    OperationCompletion, OperationContext, OperationKind, OperationTicket, ResourceOwner,
};
use isoplane_sandbox::wasm_sandbox::network::ConnectionPermit;

fn report_failure(error: &Error) {
    tracing::warn!(%error, "native I/O operation failed");
}

#[cfg(any(test, feature = "test-util"))]
fn count_denial(bindings: &dyn ResourceOwner, error: &Error) {
    if matches!(error, Error::Denied(_)) {
        if let Some(runtime) = bindings.runtime() {
            runtime.record_denial();
        }
    }
}

/// Closing a handle revokes this ticket, including a ready but undelivered wake.
struct ReactorWork {
    ticket: OperationTicket,
    operations: Arc<dyn OperationCompletion>,
    task: tokio::task::AbortHandle,
}

impl ReactorWork {
    fn attach(
        runtime: &OperationContext,
        ticket: OperationTicket,
        task: tokio::task::JoinHandle<()>,
    ) -> Self {
        let task = task.abort_handle();
        runtime.operations.attach(ticket, task.clone());
        Self {
            ticket,
            operations: runtime.operations.clone(),
            task,
        }
    }
    fn is_pending(&self) -> bool {
        self.operations.pending(self.ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_native_handle_budget_is_enforced_by_instance_resources() {
        for limit in [0, 2] {
            let mut context = super::super::tests::ctx();
            Arc::get_mut(&mut context)
                .expect("new context has no other owner")
                .configure_resources(super::super::GuestResourceLimits {
                    native_handles: limit,
                    ..Default::default()
                });
            let bindings = CellBindings::new(context.clone());
            let mut resources = context.native_io.lock();
            for _ in 0..limit {
                assert!(
                    resources
                        .call(Request::CreateTcp(AddressFamily::V4), &bindings)
                        .is_ok(),
                    "configured native slots must be available"
                );
            }
            assert!(
                resources
                    .call(Request::CreateTcp(AddressFamily::V4), &bindings)
                    .is_err(),
                "the next native handle must be refused"
            );
        }
    }

    fn resources(handles: usize) -> (Resources, CellBindings) {
        (
            Resources::new(ResourceLimits {
                handles: ResourceCount(handles),
            }),
            CellBindings::new(super::super::tests::ctx()),
        )
    }

    fn created(resources: &mut Resources, bindings: &CellBindings) -> ResourceHandle {
        match resources
            .call(Request::CreateTcp(AddressFamily::V4), bindings)
            .expect("an available native resource slot must accept a socket")
        {
            Response::Handle(handle) => handle,
            result => panic!("socket creation returned an unexpected result: {result:?}"),
        }
    }

    pub(super) struct EndpointPeer(pub(super) std::net::SocketAddr);

    impl isoplane_sandbox::wasm_sandbox::network::DestinationPolicy for EndpointPeer {
        fn authorize(
            &self,
            address: std::net::SocketAddr,
        ) -> Result<(), isoplane_sandbox::wasm_sandbox::network::DenyReason> {
            if address == self.0 {
                Ok(())
            } else {
                Err(
                    isoplane_sandbox::wasm_sandbox::network::DenyReason::NotAllowlisted(
                        address.to_string(),
                    ),
                )
            }
        }
    }

    /// An instance's socket connected to an owned peer, with the host's
    /// stream beneath it.
    struct Connected {
        resources: Resources,
        bindings: CellBindings,
        socket: ResourceHandle,
        stream: Arc<TcpStream>,
        remote: std::net::SocketAddr,
        local: std::net::SocketAddr,
        _accepted: TcpStream,
    }

    async fn connected(family: AddressFamily) -> Connected {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let remote = listener.local_addr().unwrap();
        let policy = Arc::new(
            isoplane_sandbox::wasm_sandbox::network::OutboundConnections::system(
                isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(1)
                    .expect("connection limits"),
            )
            .unwrap()
            .with_destinations(Arc::new(EndpointPeer(remote))),
        );
        let attempt = policy
            .begin_connect(
                isoplane_sandbox::wasm_sandbox::network::ConnectionOwner::new(
                    "tenant".into(),
                    InstanceId(1),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let stream = Arc::new(attempt.connect(remote).await.unwrap());
        let permit = attempt.established();
        let (accepted, local) = listener.accept().await.unwrap();
        let (mut resources, bindings) = resources(1);
        let socket = resources
            .insert(Resource::Socket(Socket {
                family,
                no_delay: Arc::new(AtomicBool::new(false)),
                keep_alive: Arc::default(),
                buffer_sizes: Arc::default(),
                streams_taken: false,
                state: Arc::new(Mutex::new(SocketState::Connected(Arc::new(
                    Connection::new(stream.clone(), permit),
                )))),
                deferred: None,
                task: None,
            }))
            .unwrap();
        Connected {
            resources,
            bindings,
            socket,
            stream,
            remote,
            local,
            _accepted: accepted,
        }
    }

    async fn connected_endpoints(family: AddressFamily) {
        let Connected {
            mut resources,
            bindings,
            socket,
            remote,
            local,
            _accepted,
            ..
        } = connected(family).await;
        for (peer, native) in [(true, remote), (false, local)] {
            let result = resources
                .call(Request::SocketAddress { socket, peer }, &bindings)
                .unwrap();
            let Response::SocketAddress(address) = result else {
                panic!("socket endpoint query returned {result:?}")
            };
            let expected = match family {
                AddressFamily::V4 => native,
                AddressFamily::V6 => {
                    let std::net::IpAddr::V4(ip) = native.ip() else {
                        panic!("test peer must be IPv4")
                    };
                    std::net::SocketAddr::new(ip.to_ipv6_mapped().into(), native.port())
                }
            };
            assert_eq!(
                address, expected,
                "guest endpoints must preserve the logical socket family and actual peer identity"
            );
        }
    }

    #[tokio::test]
    async fn ipv6_guest_endpoints_preserve_mapped_addresses_over_native_ipv4() {
        connected_endpoints(AddressFamily::V6).await;
    }

    #[tokio::test]
    async fn ipv4_guest_endpoints_preserve_native_addresses() {
        connected_endpoints(AddressFamily::V4).await;
    }

    fn keep_alive(
        resources: &mut Resources,
        bindings: &CellBindings,
        socket: ResourceHandle,
        change: Option<KeepAliveChange>,
    ) -> Result<KeepAlive, Error> {
        match resources.call(Request::KeepAlive { socket, change }, bindings)? {
            Response::KeepAlive(effective) => Ok(effective),
            response => panic!("a keep-alive request returned {response:?}"),
        }
    }

    const NANOS_PER_SEC: u64 = 1_000_000_000;

    #[tokio::test]
    async fn keep_alive_requested_on_a_connected_socket_reaches_the_host_socket_clamped() {
        use isoplane_contracts::guest::native_io::{DurationNanos, ProbeCount};
        let Connected {
            mut resources,
            bindings,
            socket,
            stream,
            _accepted,
            ..
        } = connected(AddressFamily::V4).await;
        let host = socket2::SockRef::from(stream.as_ref());
        assert!(
            !host.keepalive().unwrap(),
            "the host socket must start without keep-alive"
        );
        for change in [
            KeepAliveChange::IdleTime(DurationNanos(NANOS_PER_SEC)),
            KeepAliveChange::Interval(DurationNanos(5 * NANOS_PER_SEC)),
            KeepAliveChange::Count(ProbeCount(1_000)),
        ] {
            keep_alive(&mut resources, &bindings, socket, Some(change))
                .expect("a nonzero timing must be accepted");
        }
        assert!(
            !host.keepalive().unwrap(),
            "timings alone must not start probing"
        );
        let effective = keep_alive(
            &mut resources,
            &bindings,
            socket,
            Some(KeepAliveChange::Enabled(true)),
        )
        .expect("enabling keep-alive must succeed");
        assert_eq!(
            effective,
            KeepAlive {
                enabled: true,
                idle_time: DurationNanos(10 * NANOS_PER_SEC),
                interval: DurationNanos(5 * NANOS_PER_SEC),
                count: ProbeCount(127),
            },
            "the guest must read back the clamped settings"
        );
        assert!(host.keepalive().unwrap(), "the host socket must probe");
        // socket2 reads a socket's timings back on Unix only.
        #[cfg(unix)]
        assert_eq!(
            (
                host.tcp_keepalive_time().unwrap(),
                host.tcp_keepalive_interval().unwrap()
            ),
            (
                std::time::Duration::from_secs(10),
                std::time::Duration::from_secs(5)
            )
        );
        assert_eq!(host.tcp_keepalive_retries().unwrap(), 127);

        assert!(
            matches!(
                keep_alive(
                    &mut resources,
                    &bindings,
                    socket,
                    Some(KeepAliveChange::Count(ProbeCount(0)))
                ),
                Err(Error::InvalidArgument(_))
            ),
            "a zero probe count must be refused"
        );
        assert_eq!(
            host.tcp_keepalive_retries().unwrap(),
            127,
            "a refused change must leave the host socket as it was"
        );
        assert_eq!(
            keep_alive(&mut resources, &bindings, socket, None).unwrap(),
            effective,
            "a refused change must leave the settings the guest reads as they were"
        );

        keep_alive(
            &mut resources,
            &bindings,
            socket,
            Some(KeepAliveChange::Enabled(false)),
        )
        .expect("disabling keep-alive must succeed");
        assert!(
            !host.keepalive().unwrap(),
            "disabling must stop the host socket probing"
        );
    }

    #[test]
    fn keep_alive_requested_before_connecting_is_held_for_the_connection() {
        use isoplane_contracts::guest::native_io::DurationNanos;
        let (mut resources, bindings) = resources(1);
        assert!(resources.idle_timers().is_none());
        let socket = created(&mut resources, &bindings);
        assert_eq!(
            resources
                .idle_timers()
                .expect("an idle socket arms the stop")
                .earliest_deadline,
            None
        );
        let initial = keep_alive(&mut resources, &bindings, socket, None)
            .expect("an unconnected socket must report its settings");
        assert!(!initial.enabled, "keep-alive must start disabled");
        for change in [
            KeepAliveChange::Enabled(true),
            KeepAliveChange::IdleTime(DurationNanos(NANOS_PER_SEC)),
        ] {
            keep_alive(&mut resources, &bindings, socket, Some(change))
                .expect("an unconnected socket must accept keep-alive settings");
        }
        assert_eq!(
            keep_alive(&mut resources, &bindings, socket, None).unwrap(),
            KeepAlive {
                enabled: true,
                idle_time: DurationNanos(10 * NANOS_PER_SEC),
                ..initial
            },
            "the socket must hold the clamped settings until it connects"
        );
    }

    fn buffer_size(
        resources: &mut Resources,
        bindings: &CellBindings,
        socket: ResourceHandle,
        buffer: SocketBuffer,
        requested: Option<u64>,
    ) -> Result<ByteCount, Error> {
        let request = Request::BufferSize {
            socket,
            buffer,
            requested: requested.map(ByteCount),
        };
        match resources.call(request, bindings)? {
            Response::BufferSize(size) => Ok(size),
            response => panic!("a buffer-size request returned {response:?}"),
        }
    }

    struct SocketBufferBytes {
        receive: usize,
        send: usize,
    }

    /// The receive and send sizes this host OS reports for a socket given
    /// `bytes` for each, which Linux, unlike other systems, doubles.
    fn as_the_kernel_reports(bytes: usize) -> SocketBufferBytes {
        let reference = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .expect("a reference socket must open");
        reference.set_recv_buffer_size(bytes).unwrap();
        reference.set_send_buffer_size(bytes).unwrap();
        SocketBufferBytes {
            receive: reference.recv_buffer_size().unwrap(),
            send: reference.send_buffer_size().unwrap(),
        }
    }

    #[tokio::test]
    async fn a_buffer_size_requested_on_a_connected_socket_reaches_the_host_socket_clamped() {
        let Connected {
            mut resources,
            bindings,
            socket,
            stream,
            _accepted,
            ..
        } = connected(AddressFamily::V4).await;
        let host = socket2::SockRef::from(stream.as_ref());
        let kernel_send_bytes = host.send_buffer_size().unwrap();

        assert_eq!(
            buffer_size(
                &mut resources,
                &bindings,
                socket,
                SocketBuffer::Receive,
                Some(1)
            ),
            Ok(ByteCount(4_096)),
            "the guest must read back a one-byte receive buffer raised to the floor"
        );
        let floor_receive_bytes = as_the_kernel_reports(4_096).receive;
        assert_eq!(host.recv_buffer_size().unwrap(), floor_receive_bytes);
        assert_eq!(
            host.send_buffer_size().unwrap(),
            kernel_send_bytes,
            "sizing the receive buffer must leave the send buffer to the kernel"
        );

        assert_eq!(
            buffer_size(
                &mut resources,
                &bindings,
                socket,
                SocketBuffer::Send,
                Some(1 << 30)
            ),
            Ok(ByteCount(212_992)),
            "the guest must read back a 1 GiB send buffer cut to the ceiling"
        );
        let ceiling_send_bytes = as_the_kernel_reports(212_992).send;
        assert_eq!(host.send_buffer_size().unwrap(), ceiling_send_bytes);

        assert!(
            matches!(
                buffer_size(
                    &mut resources,
                    &bindings,
                    socket,
                    SocketBuffer::Receive,
                    Some(0)
                ),
                Err(Error::InvalidArgument(_))
            ),
            "a zero size must be refused"
        );
        assert_eq!(
            host.recv_buffer_size().unwrap(),
            floor_receive_bytes,
            "a refused size must leave the host socket as it was"
        );
        assert_eq!(
            buffer_size(
                &mut resources,
                &bindings,
                socket,
                SocketBuffer::Receive,
                None
            ),
            Ok(ByteCount(4_096)),
            "a refused size must leave the size the guest reads as it was"
        );
    }

    #[test]
    fn a_buffer_size_requested_before_connecting_is_held_for_the_connection() {
        let (mut resources, bindings) = resources(1);
        let socket = created(&mut resources, &bindings);
        let mut size = |buffer, requested| {
            buffer_size(&mut resources, &bindings, socket, buffer, requested)
                .expect("an unconnected socket must accept and report buffer sizes")
        };
        assert_eq!(
            size(SocketBuffer::Send, None),
            ByteCount(65_536),
            "a buffer the guest has not sized must read as the nominal size"
        );
        size(SocketBuffer::Send, Some(100_000));
        assert_eq!(
            (size(SocketBuffer::Send, None), size(SocketBuffer::Receive, None)),
            (ByteCount(100_000), ByteCount(65_536)),
            "the socket must hold the send size until it connects, leaving the receive buffer unsized"
        );
    }

    #[test]
    fn exhausting_native_handles_refuses_allocation_until_a_resource_is_dropped() {
        let (mut resources, bindings) = resources(1);
        let socket = created(&mut resources, &bindings);
        assert!(
            matches!(
                resources.call(Request::CreateTcp(AddressFamily::V4), &bindings),
                Err(Error::ResourceLimit)
            ),
            "a second socket must exceed the instance's one-handle budget"
        );
        resources
            .call(
                Request::Drop {
                    handle: socket,
                    kind: ResourceKind::Tcp,
                },
                &bindings,
            )
            .expect("dropping the owned socket must release its resource slot");
        assert!(resources.idle_timers().is_none());
        let replacement = created(&mut resources, &bindings);
        assert_ne!(
            socket, replacement,
            "dropped handles must never alias replacement resources"
        );
    }

    #[test]
    fn a_pollable_destructor_cannot_drop_a_socket() {
        let (mut resources, bindings) = resources(1);
        let socket = created(&mut resources, &bindings);
        assert!(
            matches!(resources.call(Request::Drop { handle: socket, kind: ResourceKind::Pollable }, &bindings),
            Err(Error::InvalidHandle(handle)) if handle == socket),
            "readiness capability must not destroy a native socket"
        );
        assert!(
            resources.socket(socket).is_ok(),
            "a refused destructor must retain the socket"
        );
    }

    #[test]
    fn another_instances_socket_handle_has_no_authority() {
        let (mut first, bindings) = resources(1);
        let socket = created(&mut first, &bindings);
        let (mut second, second_bindings) = resources(1);
        assert!(
            matches!(second.call(Request::FinishConnect(socket), &second_bindings), Err(Error::InvalidHandle(handle)) if handle == socket),
            "a socket handle from another instance must not resolve in this instance"
        );
    }

    #[test]
    fn a_socket_cannot_finish_a_connection_that_has_not_started() {
        let (mut resources, bindings) = resources(1);
        let socket = created(&mut resources, &bindings);
        assert!(
            matches!(
                resources.call(Request::FinishConnect(socket), &bindings),
                Err(Error::InvalidState(_))
            ),
            "an unconnected socket must not manufacture stream handles"
        );
    }

    #[test]
    fn a_socket_handle_cannot_authorize_dns_resolution() {
        let (mut resources, bindings) = resources(2);
        let socket = created(&mut resources, &bindings);
        assert!(
            matches!(resources.call(Request::Resolve { network: socket, name: "example.test".into() }, &bindings), Err(Error::InvalidHandle(handle)) if handle == socket),
            "DNS must require the instance's network authority"
        );
    }

    #[test]
    fn a_socket_pollable_cannot_authorize_a_stream_send() {
        let (mut resources, bindings) = resources(2);
        let socket = created(&mut resources, &bindings);
        let Response::Handle(pollable) = resources
            .call(Request::Subscribe(socket), &bindings)
            .expect("an owned socket must permit a subscription")
        else {
            panic!("a subscription must return its handle")
        };
        assert!(
            matches!(
                resources.call(
                    Request::TrySend {
                        pollables: vec![pollable],
                        bytes: vec![1]
                    },
                    &bindings
                ),
                Err(Error::InvalidState(_))
            ),
            "only a connected output stream's pollable may authorize sending bytes"
        );
    }

    #[test]
    fn a_socket_refuses_a_destination_from_another_address_family() {
        let (mut resources, bindings) = resources(2);
        let socket = created(&mut resources, &bindings);
        let Response::Handle(network) = resources
            .call(Request::Network, &bindings)
            .expect("the instance must acquire network authority")
        else {
            panic!("network creation must return its handle")
        };
        assert!(
            matches!(
                resources.call(
                    Request::Connect {
                        socket,
                        network,
                        destination: "[::1]:443".parse().expect("the IPv6 endpoint must parse")
                    },
                    &bindings
                ),
                Err(Error::InvalidState(_))
            ),
            "an IPv4 socket must reject an IPv6 destination before reactor work starts"
        );
    }

    #[test]
    fn an_unready_poll_returns_an_explicit_refusal_instead_of_waiting() {
        let (mut resources, bindings) = resources(2);
        let socket = created(&mut resources, &bindings);
        let Response::Handle(subscription) = resources
            .call(Request::Subscribe(socket), &bindings)
            .expect("an owned socket must support readiness subscription")
        else {
            panic!("subscription must return a handle")
        };
        assert!(
            matches!(
                resources.call(Request::Poll(vec![subscription]), &bindings),
                Err(Error::Unsupported(_))
            ),
            "a poll with no ready resource must refuse synchronous waiting"
        );
    }
}

impl Drop for ReactorWork {
    fn drop(&mut self) {
        self.operations.discard(self.ticket);
        self.task.abort();
    }
}

/// Maximum simultaneously retained native handles for an instance.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceCount(pub usize);

/// Bounds the host records retained on behalf of one instance.
pub(crate) struct ResourceLimits {
    pub handles: ResourceCount,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            handles: ResourceCount(super::GuestResourceLimits::default().native_handles),
        }
    }
}

struct Connection {
    stream: Arc<TcpStream>,
    _permit: ConnectionPermit,
}

impl Connection {
    fn new(stream: Arc<TcpStream>, permit: ConnectionPermit) -> Self {
        Self {
            stream,
            _permit: permit,
        }
    }
}

enum SocketState {
    Created(AddressFamily),
    Connecting,
    Connected(Arc<Connection>),
    Failed(Error),
}

struct Socket {
    family: AddressFamily,
    no_delay: Arc<AtomicBool>,
    keep_alive: Arc<Mutex<keep_alive::Settings>>,
    buffer_sizes: Arc<Mutex<buffer_sizes::Settings>>,
    streams_taken: bool,
    state: Arc<Mutex<SocketState>>,
    /// An authorized connect the dispatch had no future for when it asked;
    /// it starts when the guest polls the socket and a future is free.
    deferred: Option<std::net::SocketAddr>,
    task: Option<ReactorWork>,
}

struct Timer {
    /// When the timer is due, on the reactor's clock; `None` for one created
    /// ready.
    deadline: Option<tokio::time::Instant>,
    /// Ends with the dispatch that armed it; the deadline does not.
    wake: Option<ReactorWork>,
}

impl Timer {
    /// Whether the guest sees the timer as ready in the slice that began at
    /// `slice`.
    ///
    /// SECURITY: side-channel mitigation. Judged against the slice's start,
    /// never the live clock, so a timer cannot become ready while the guest
    /// runs. Otherwise a guest could arm a timer, run the code it wants to
    /// time, and poll: the answer would say whether that code took longer than
    /// the timer, a clock as fine as one host call, which is what
    /// Spectre-class attacks need and the frozen slice clock denies them.
    fn ready_in(&self, slice: tokio::time::Instant) -> bool {
        self.deadline.is_none_or(|deadline| deadline <= slice)
    }

    /// Arms a wake in the current dispatch for a timer not yet due, if it has
    /// none, so a guest that waits on a timer created in an earlier dispatch is
    /// still woken by it.
    fn refresh(
        &mut self,
        slice: tokio::time::Instant,
        bindings: &dyn ResourceOwner,
    ) -> Result<(), Error> {
        let Some(deadline) = self.deadline.filter(|_| !self.ready_in(slice)) else {
            return Ok(());
        };
        if !self.wake.as_ref().is_some_and(ReactorWork::is_pending) {
            let runtime = bindings
                .runtime()
                .ok_or(Error::Unsupported("native timer without reactor"))?;
            self.wake = arm_timer(deadline, &runtime)?;
        }
        Ok(())
    }
}

/// The import that makes a timer a host future rather than a native resource;
/// its timers count toward the same limit.
#[cfg(feature = "rust-guests")]
pub(crate) const DEADLINE_IMPORT: &str = "clock_deadline_in";

/// `duration` rounded up to the guest clock's quantum.
///
/// SECURITY: side-channel mitigation. No timer is finer than the clock the
/// guest reads, or comparing timers would measure below the clock's quantum.
fn quantized(duration: isoplane_contracts::guest::native_io::DurationNanos) -> std::time::Duration {
    let quantum_ns = isoplane_contracts::guest::pal::CLOCK_QUANTUM_NS as u64;
    std::time::Duration::from_nanos(duration.0.div_ceil(quantum_ns).saturating_mul(quantum_ns))
}

pub(crate) fn reactor_now(runtime: &OperationContext) -> tokio::time::Instant {
    reactor_now_on(&runtime.reactor)
}

/// Now, on the reactor's clock, which tests pause and advance.
pub(crate) fn reactor_now_on(reactor: &tokio::runtime::Handle) -> tokio::time::Instant {
    let _reactor = reactor.enter();
    tokio::time::Instant::now()
}

/// The wake for a timer's deadline, or `None` while the dispatch has no
/// future to spare: the timer keeps its deadline and the next poll arms it.
fn arm_timer(
    deadline: tokio::time::Instant,
    runtime: &OperationContext,
) -> Result<Option<ReactorWork>, Error> {
    let Ok(ticket) = runtime.operations.reserve(
        OperationKind::RearmablePoll,
        isoplane_contracts::guest::native_io::canonical::POLL_IMPORT,
    ) else {
        return Ok(None);
    };
    let completion = runtime.clone();
    let task = runtime.spawn(async move {
        tokio::time::sleep_until(deadline).await;
        completion
            .operations
            .complete(ticket, ResultRecord::Ok(Vec::new()));
    });
    Ok(Some(ReactorWork::attach(runtime, ticket, task)))
}

enum Resource {
    Network,
    Addresses(Addresses),
    Socket(Socket),
    Input(Input),
    Output(Output),
    Error(StreamFailure),
    Subscription(ResourceHandle),
    Timer(Timer),
}

/// What a failed stream operation leaves behind for the guest to inspect.
struct StreamFailure {
    message: String,
    code: isoplane_contracts::guest::native_io::network_error::NetworkErrorCode,
}

/// Retained by InstanceCtx across Store destruction and released with its owner.
pub(crate) struct Resources {
    next: u32,
    /// When the guest's current slice began, on the reactor's clock.
    /// SECURITY: everything the guest observes of timers is judged against
    /// this, never the live clock; see [`Timer::ready_in`].
    slice: Option<tokio::time::Instant>,
    prepared: Option<isoplane_contracts::guest::native_io::PreparedResources>,
    limits: ResourceLimits,
    entries: BTreeMap<ResourceHandle, Resource>,
    network: Option<ResourceHandle>,
    resolved: BTreeSet<std::net::IpAddr>,
}

/// What an idle instance that opted in to running timers between requests is
/// waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleTimers {
    /// The earliest deadline of a timer still pending, if one is.
    pub(crate) earliest_deadline: Option<tokio::time::Instant>,
}

impl Resources {
    #[cfg(feature = "rust-guests")]
    pub(crate) fn slice_start(&self) -> Option<tokio::time::Instant> {
        self.slice
    }

    /// The timers the instance holds against
    /// [`isoplane_contracts::guest::native_io::MAX_TIMERS`]: its native timers and, for a
    /// Rust guest, its pending `clock_deadline_in` futures.
    #[cfg_attr(
        not(feature = "rust-guests"),
        expect(unused_variables, reason = "only a Rust guest holds deadline futures")
    )]
    pub(crate) fn timers(&self, bindings: &dyn ResourceOwner) -> usize {
        let timers = self
            .entries
            .values()
            .filter(|resource| matches!(resource, Resource::Timer(_)))
            .count();
        #[cfg(feature = "rust-guests")]
        let timers = timers
            + bindings.runtime().map_or(0, |runtime| {
                runtime.operations.pending_for_import(DEADLINE_IMPORT)
            });
        timers
    }

    /// Fixes what the guest observes of timers for the slice beginning `now`.
    pub(crate) fn begin_slice(&mut self, now: tokio::time::Instant) {
        self.slice = Some(now);
    }

    /// The current slice's start. A caller that never began one, such as a
    /// test driving resources directly, gets a slice that begins now.
    fn slice(&mut self, bindings: &dyn ResourceOwner) -> tokio::time::Instant {
        *self.slice.get_or_insert_with(|| match bindings.runtime() {
            Some(runtime) => reactor_now(&runtime),
            None => tokio::time::Instant::now(),
        })
    }

    pub(crate) fn idle_timers(&self) -> Option<IdleTimers> {
        // A timer the guest already saw as ready has been handled or ignored.
        let earliest_deadline = self
            .entries
            .values()
            .filter_map(|resource| match resource {
                Resource::Timer(timer) => timer
                    .deadline
                    .filter(|_| self.slice.is_none_or(|slice| !timer.ready_in(slice))),
                _ => None,
            })
            .min();
        if earliest_deadline.is_none()
            && !self.entries.values().any(|resource| {
                matches!(
                    resource,
                    Resource::Socket(_) | Resource::Input(_) | Resource::Output(_)
                )
            })
        {
            return None;
        }
        Some(IdleTimers { earliest_deadline })
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.next = 1;
        self.slice = None;
        self.prepared = None;
        self.network = None;
        self.resolved.clear();
    }

    pub(crate) fn new(limits: ResourceLimits) -> Self {
        Self {
            next: 1,
            slice: None,
            prepared: None,
            limits,
            entries: BTreeMap::new(),
            network: None,
            resolved: BTreeSet::new(),
        }
    }

    /// The resources initialization leaves for the template, at `now` on the
    /// reactor's clock.
    pub(crate) fn prepared(
        &self,
        now: tokio::time::Instant,
    ) -> Result<isoplane_contracts::guest::native_io::PreparedResources, Error> {
        let mut retained = BTreeMap::<&'static str, usize>::new();
        let mut ready_pollables = Vec::new();
        let mut pending_timers = Vec::new();
        for (&handle, resource) in &self.entries {
            let kind = match resource {
                Resource::Network => continue,
                Resource::Timer(timer) => {
                    match timer.deadline.filter(|&deadline| deadline > now) {
                        Some(deadline) => pending_timers.push(
                            isoplane_contracts::guest::native_io::PreparedTimer {
                                handle,
                                remaining_ms: u64::try_from(
                                    (deadline - now).as_nanos().div_ceil(1_000_000),
                                )
                                .unwrap_or(u64::MAX),
                            },
                        ),
                        None => ready_pollables.push(handle),
                    }
                    continue;
                }
                Resource::Addresses(_) => {
                    "initialization retains a DNS result; dispose it before capture"
                }
                Resource::Socket(_) => {
                    "initialization retains a TCP socket; dispose it before capture"
                }
                Resource::Input(_) => {
                    "initialization retains an input stream; dispose it before capture"
                }
                Resource::Output(_) => {
                    "initialization retains an output stream; dispose it before capture"
                }
                Resource::Error(_) => {
                    "initialization retains a stream error; dispose it before capture"
                }
                Resource::Subscription(_) => {
                    "initialization retains a readiness subscription; dispose it before capture"
                }
            };
            *retained.entry(kind).or_default() += 1;
        }
        if let Some((&kind, _)) = retained.first_key_value() {
            tracing::warn!(
                ?retained,
                "initialization capture refused retained native resources"
            );
            return Err(Error::InvalidState(kind));
        }
        Ok(isoplane_contracts::guest::native_io::PreparedResources {
            next_handle: self.next,
            network: self.network,
            ready_pollables,
            pending_timers,
        })
    }

    /// Restores the template's resources in an instance activated at `now` on
    /// the reactor's clock.
    pub(crate) fn restore_prepared(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
        now: tokio::time::Instant,
    ) -> Result<(), Error> {
        if let Some(previous) = &self.prepared {
            return if previous == prepared {
                Ok(())
            } else {
                Err(Error::InvalidState(
                    "retained native resources belong to a different template",
                ))
            };
        }
        if !self.entries.is_empty() || self.next != 1 {
            return Err(Error::InvalidState(
                "native resources must be restored before use",
            ));
        }
        let handles: BTreeSet<_> = prepared
            .network
            .iter()
            .chain(&prepared.ready_pollables)
            .chain(prepared.pending_timers.iter().map(|timer| &timer.handle))
            .copied()
            .collect();
        let count = prepared.ready_pollables.len()
            + prepared.pending_timers.len()
            + usize::from(prepared.network.is_some());
        if prepared.next_handle == 0
            || handles.len() != count
            || handles
                .iter()
                .any(|handle| handle.0 == 0 || handle.0 >= prepared.next_handle)
        {
            return Err(Error::InvalidState(
                "invalid prepared native handle sequence",
            ));
        }
        self.reserve(ResourceCount(count))?;
        if let Some(handle) = prepared.network {
            self.entries.insert(handle, Resource::Network);
        }
        for &handle in &prepared.ready_pollables {
            self.entries.insert(
                handle,
                Resource::Timer(Timer {
                    deadline: None,
                    wake: None,
                }),
            );
        }
        for timer in &prepared.pending_timers {
            self.entries.insert(
                timer.handle,
                Resource::Timer(Timer {
                    deadline: Some(now + std::time::Duration::from_millis(timer.remaining_ms)),
                    wake: None,
                }),
            );
        }
        self.next = prepared.next_handle;
        self.network = prepared.network;
        self.prepared = Some(prepared.clone());
        Ok(())
    }

    fn reserve(&self, count: ResourceCount) -> Result<(), Error> {
        if self
            .entries
            .len()
            .saturating_add(self.resolved.len())
            .saturating_add(count.0)
            > self.limits.handles.0
            || self
                .next
                .checked_add(u32::try_from(count.0).map_err(|_| Error::ResourceLimit)?)
                .is_none()
        {
            return Err(Error::ResourceLimit);
        }
        Ok(())
    }

    fn insert(&mut self, resource: Resource) -> Result<ResourceHandle, Error> {
        self.reserve(ResourceCount(1))?;
        let handle = ResourceHandle(self.next);
        self.next += 1;
        self.entries.insert(handle, resource);
        Ok(handle)
    }

    fn socket(&self, handle: ResourceHandle) -> Result<Arc<Mutex<SocketState>>, Error> {
        self.tcp(handle).map(|socket| socket.state.clone())
    }

    fn tcp(&self, handle: ResourceHandle) -> Result<&Socket, Error> {
        match self.entries.get(&handle) {
            Some(Resource::Socket(socket)) => Ok(socket),
            Some(
                Resource::Network
                | Resource::Addresses(_)
                | Resource::Error(_)
                | Resource::Input(_)
                | Resource::Output(_)
                | Resource::Subscription(_)
                | Resource::Timer(_),
            )
            | None => Err(Error::InvalidHandle(handle)),
        }
    }

    pub(crate) fn call(
        &mut self,
        request: Request,
        bindings: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        let operation = match &request {
            Request::Network => "network",
            Request::Resolve { .. } => "resolve",
            Request::NextAddress(_) => "next_address",
            Request::CreateTcp(_) => "create_tcp",
            Request::Connect { .. } => "connect",
            Request::FinishConnect(_) => "finish_connect",
            Request::Read { .. } => "read",
            Request::TrySend { .. } => "send",
            Request::ErrorMessage(_) => "error_message",
            Request::ErrorCode(_) => "error_code",
            Request::SocketAddress { .. } => "socket_address",
            Request::NoDelay { .. } => "no_delay",
            Request::KeepAlive { .. } => "keep_alive",
            Request::BufferSize { .. } => "buffer_size",
            Request::Shutdown { .. } => "shutdown",
            Request::Subscribe(_) => "subscribe",
            Request::Timer(_) => "timer",
            Request::Ready(_) => "ready",
            Request::Poll(_) => "poll",
            Request::Drop { .. } => "drop",
        };
        let observes_completion = matches!(
            &request,
            Request::NextAddress(_) | Request::FinishConnect(_)
        );
        let span = tracing::info_span!("native_io", tenant = %bindings.tenant(), instance = %bindings.instance(), operation);
        let _entered = span.enter();
        let result = self.execute(request, bindings);
        if let Err(error) = &result {
            let already_reported = observes_completion
                && matches!(
                    error,
                    Error::Dns { .. } | Error::Connection { .. } | Error::Denied(_)
                );
            if !already_reported && !matches!(error, Error::WouldBlock) {
                #[cfg(any(test, feature = "test-util"))]
                count_denial(bindings, error);
                report_failure(error);
            }
        }
        result
    }

    fn execute(
        &mut self,
        request: Request,
        bindings: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        match request {
            Request::NoDelay { socket, enabled } => {
                self.no_delay(socket, enabled).map(Response::NoDelay)
            }
            Request::KeepAlive { socket, change } => {
                self.keep_alive(socket, change).map(Response::KeepAlive)
            }
            Request::BufferSize {
                socket,
                buffer,
                requested,
            } => self
                .buffer_size(socket, buffer, requested)
                .map(Response::BufferSize),
            Request::Network => {
                if let Some(handle) = self.network {
                    return Ok(Response::Handle(handle));
                }
                let handle = self.insert(Resource::Network)?;
                self.network = Some(handle);
                Ok(Response::Handle(handle))
            }
            Request::Resolve { network, name } => {
                if !matches!(self.entries.get(&network), Some(Resource::Network)) {
                    return Err(Error::InvalidHandle(network));
                }
                self.reserve(ResourceCount(1))?;
                let mut addresses = Addresses::new(name, self.limits.handles);
                addresses.arm(bindings)?;
                self.insert(Resource::Addresses(addresses))
                    .map(Response::Handle)
            }
            Request::NextAddress(handle) => {
                let address = match self.entries.get_mut(&handle) {
                    Some(Resource::Addresses(addresses)) => addresses.next()?,
                    // New resource kinds cannot carry DNS answer authority.
                    _ => return Err(Error::InvalidHandle(handle)),
                };
                if let Some(address) = address {
                    if !self.resolved.contains(&address) {
                        self.reserve(ResourceCount(1))?;
                    }
                    self.resolved.insert(address);
                }
                Ok(Response::Address(address))
            }
            Request::CreateTcp(family) => self
                .insert(Resource::Socket(Socket {
                    family,
                    no_delay: Arc::new(AtomicBool::new(false)),
                    keep_alive: Arc::default(),
                    buffer_sizes: Arc::default(),
                    streams_taken: false,
                    state: Arc::new(Mutex::new(SocketState::Created(family))),
                    deferred: None,
                    task: None,
                }))
                .map(Response::Handle),
            Request::Connect {
                socket,
                network,
                destination,
            } => self.connect(bindings, socket, network, destination),
            Request::FinishConnect(handle) => {
                let state = self.socket(handle)?;
                match &*state.lock() {
                    SocketState::Connected(_) => {}
                    SocketState::Connecting => return Err(Error::WouldBlock),
                    SocketState::Created(_) => {
                        return Err(Error::InvalidState("connect has not started"))
                    }
                    SocketState::Failed(error) => return Err(error.clone()),
                }
                if let Some(Resource::Socket(socket)) = self.entries.get(&handle) {
                    if socket.streams_taken {
                        return Err(Error::InvalidState("connected streams already acquired"));
                    }
                }
                self.reserve(ResourceCount(2))?;
                let input = self.insert(Resource::Input(Input::new(state.clone())))?;
                let output = self.insert(Resource::Output(Output::new(state)))?;
                if let Some(Resource::Socket(socket)) = self.entries.get_mut(&handle) {
                    socket.streams_taken = true;
                }
                Ok(Response::Streams { input, output })
            }
            Request::Read { stream, length } => {
                let result = match self.entries.get_mut(&stream) {
                    Some(Resource::Input(input)) => input.read(length, bindings),
                    _ => return Err(Error::InvalidHandle(stream)),
                };
                if let Err(error) = &result {
                    #[cfg(any(test, feature = "test-util"))]
                    count_denial(bindings, error);
                    report_failure(error);
                }
                self.stream_result(result)
            }
            Request::TrySend { pollables, bytes } => {
                let target = pollables
                    .into_iter()
                    .find_map(|handle| match self.entries.get(&handle) {
                        Some(Resource::Subscription(target))
                            if matches!(self.entries.get(target), Some(Resource::Output(_))) =>
                        {
                            Some(*target)
                        }
                        // Only output pollables authorize native sends; other resource kinds add no authority.
                        _ => None,
                    })
                    .ok_or(Error::InvalidState("native send has no output pollable"))?;
                self.output(target)?.send(&bytes, bindings)
            }
            Request::ErrorMessage(handle) => match self.entries.get(&handle) {
                Some(Resource::Error(failure)) => {
                    Ok(Response::Bytes(failure.message.as_bytes().to_vec()))
                }
                _ => Err(Error::InvalidHandle(handle)),
            },
            Request::ErrorCode(handle) => match self.entries.get(&handle) {
                Some(Resource::Error(failure)) => Ok(Response::ErrorCode(failure.code)),
                _ => Err(Error::InvalidHandle(handle)),
            },
            Request::SocketAddress { socket, peer } => {
                let socket = self.tcp(socket)?;
                let connection = streams::connection(&socket.state)?;
                let address = if peer {
                    connection.stream.peer_addr()
                } else {
                    connection.stream.local_addr()
                }
                .map_err(Error::from)?;
                let address = match (socket.family, address) {
                    (AddressFamily::V6, std::net::SocketAddr::V4(address)) => {
                        std::net::SocketAddr::new(
                            address.ip().to_ipv6_mapped().into(),
                            address.port(),
                        )
                    }
                    (AddressFamily::V4, _) | (AddressFamily::V6, std::net::SocketAddr::V6(_)) => {
                        address
                    }
                };
                Ok(Response::SocketAddress(address))
            }
            Request::Shutdown { socket, how } => {
                let state = self.socket(socket)?;
                let connection = streams::connection(&state)?;
                socket2::SockRef::from(connection.stream.as_ref())
                    .shutdown(how)
                    .map_err(Error::from)?;
                Ok(Response::Done)
            }
            Request::Subscribe(handle) => {
                match self.entries.get(&handle) {
                    Some(
                        Resource::Socket(_)
                        | Resource::Input(_)
                        | Resource::Output(_)
                        | Resource::Addresses(_),
                    ) => {}
                    Some(
                        Resource::Network
                        | Resource::Error(_)
                        | Resource::Subscription(_)
                        | Resource::Timer(_),
                    )
                    | None => return Err(Error::InvalidHandle(handle)),
                }
                self.insert(Resource::Subscription(handle))
                    .map(Response::Handle)
            }
            Request::Timer(duration) => {
                self.reserve(ResourceCount(1))?;
                if self.timers(bindings) >= isoplane_contracts::guest::native_io::MAX_TIMERS {
                    return Err(Error::ResourceLimit);
                }
                let timer = if duration.0 == 0 {
                    Timer {
                        deadline: None,
                        wake: None,
                    }
                } else {
                    let runtime = bindings
                        .runtime()
                        .ok_or(Error::Unsupported("native timer without reactor"))?;
                    // SECURITY: side-channel mitigation. Counted from the
                    // slice's start, not from when the guest asked: two timers
                    // armed at different points in one slice would otherwise
                    // fire in an order that reveals the time between them.
                    let deadline = self.slice(bindings) + quantized(duration);
                    let wake = arm_timer(deadline, &runtime)?;
                    Timer {
                        deadline: Some(deadline),
                        wake,
                    }
                };
                self.insert(Resource::Timer(timer)).map(Response::Handle)
            }
            Request::Ready(handle) => {
                let slice = self.slice(bindings);
                self.refresh_timer(handle, slice, bindings)?;
                self.ready(handle, slice).map(Response::Ready)
            }
            Request::Poll(handles) => {
                let slice = self.slice(bindings);
                let mut indexes = Vec::new();
                for (index, handle) in handles.into_iter().enumerate() {
                    self.refresh_timer(handle, slice, bindings)?;
                    if self.ready(handle, slice)? {
                        indexes.push(u32::try_from(index).map_err(|_| Error::ResourceLimit)?);
                    } else {
                        self.arm(handle, bindings)?;
                    }
                }
                if indexes.is_empty() {
                    return Err(Error::Unsupported(
                        "blocking poll on an empty guest stack boundary",
                    ));
                }
                Ok(Response::ReadyIndexes(indexes))
            }
            Request::Drop { handle, kind } => {
                let resource = self
                    .entries
                    .get(&handle)
                    .ok_or(Error::InvalidHandle(handle))?;
                let valid = matches!(
                    (kind, resource),
                    (ResourceKind::Tcp, Resource::Socket(_))
                        | (ResourceKind::Addresses, Resource::Addresses(_))
                        | (ResourceKind::Error, Resource::Error(_))
                        | (ResourceKind::Input, Resource::Input(_))
                        | (ResourceKind::Output, Resource::Output(_))
                        | (
                            ResourceKind::Pollable,
                            Resource::Timer(_) | Resource::Subscription(_)
                        )
                );
                if !valid {
                    return Err(Error::InvalidHandle(handle));
                }
                if let Some(Resource::Socket(socket)) = self.entries.remove(&handle) {
                    *socket.state.lock() =
                        SocketState::Failed(Error::InvalidState("socket disposed"));
                }
                Ok(Response::Done)
            }
        }
    }

    fn refresh_timer(
        &mut self,
        handle: ResourceHandle,
        slice: tokio::time::Instant,
        bindings: &dyn ResourceOwner,
    ) -> Result<(), Error> {
        match self.entries.get_mut(&handle) {
            Some(Resource::Timer(timer)) => timer.refresh(slice, bindings),
            _ => Ok(()),
        }
    }

    /// A pollable the guest polled and found not ready is one it waits on:
    /// arms the readiness wake a blocked read or send would, so a guest that
    /// checks readiness instead of attempting the operation (a zero-byte
    /// read, `Socket.Poll`) has a wake to park on, and starts a connect or
    /// lookup the dispatch had no future for when it asked. A pollable that
    /// stays unarmed because the dispatch's cap is full is armed by a later
    /// poll, after one of the dispatch's futures completes: the guest's poll
    /// list is the queue, and the host holds no more than the cap.
    fn arm(&mut self, handle: ResourceHandle, bindings: &dyn ResourceOwner) -> Result<(), Error> {
        let Some(Resource::Subscription(target)) = self.entries.get(&handle) else {
            return Ok(());
        };
        let target = *target;
        match self.entries.get_mut(&target) {
            Some(Resource::Input(input)) => input.arm(bindings),
            Some(Resource::Output(output)) => output.arm(bindings),
            Some(Resource::Addresses(addresses)) => addresses.arm(bindings),
            Some(Resource::Socket(socket)) => match socket.deferred.take() {
                Some(destination) => self.start_connect(bindings, target, destination),
                None => Ok(()),
            },
            Some(
                Resource::Network
                | Resource::Error(_)
                | Resource::Subscription(_)
                | Resource::Timer(_),
            )
            | None => Ok(()),
        }
    }

    fn ready(&self, handle: ResourceHandle, slice: tokio::time::Instant) -> Result<bool, Error> {
        match self.entries.get(&handle) {
            Some(Resource::Timer(timer)) => Ok(timer.ready_in(slice)),
            Some(Resource::Subscription(target)) => match self.entries.get(target) {
                Some(Resource::Addresses(addresses)) => Ok(addresses.ready()),
                Some(Resource::Socket(socket)) => match &*socket.state.lock() {
                    SocketState::Created(_) | SocketState::Connecting => Ok(false),
                    SocketState::Connected(_) | SocketState::Failed(_) => Ok(true),
                },
                Some(Resource::Input(input)) => input.ready(),
                Some(Resource::Output(output)) => output.ready(),
                Some(
                    Resource::Network
                    | Resource::Error(_)
                    | Resource::Subscription(_)
                    | Resource::Timer(_),
                )
                | None => Err(Error::InvalidHandle(*target)),
            },
            Some(
                Resource::Network
                | Resource::Addresses(_)
                | Resource::Error(_)
                | Resource::Socket(_)
                | Resource::Input(_)
                | Resource::Output(_),
            )
            | None => Err(Error::InvalidHandle(handle)),
        }
    }

    fn output(&mut self, handle: ResourceHandle) -> Result<&mut Output, Error> {
        match self.entries.get_mut(&handle) {
            Some(Resource::Output(output)) => Ok(output),
            _ => Err(Error::InvalidHandle(handle)),
        }
    }

    fn stream_result(&mut self, result: Result<Response, Error>) -> Result<Response, Error> {
        match result {
            Ok(response) => Ok(response),
            Err(error) => self
                .insert(Resource::Error(StreamFailure {
                    message: error.to_string(),
                    code: error.network_error_code(),
                }))
                .map(Response::StreamError),
        }
    }

    fn no_delay(&self, handle: ResourceHandle, enabled: Option<bool>) -> Result<bool, Error> {
        let socket = self.tcp(handle)?;
        let state = socket.state.lock();
        match &*state {
            SocketState::Connected(connection) => {
                if let Some(enabled) = enabled {
                    connection
                        .stream
                        .set_nodelay(enabled)
                        .map_err(Error::from)?;
                }
                connection.stream.nodelay().map_err(Error::from)
            }
            SocketState::Created(_) | SocketState::Connecting | SocketState::Failed(_) => {
                if let Some(enabled) = enabled {
                    socket.no_delay.store(enabled, Ordering::Relaxed);
                }
                Ok(socket.no_delay.load(Ordering::Relaxed))
            }
        }
    }

    fn keep_alive(
        &self,
        handle: ResourceHandle,
        change: Option<KeepAliveChange>,
    ) -> Result<KeepAlive, Error> {
        let socket = self.tcp(handle)?;
        let state = socket.state.lock();
        let mut settings = socket.keep_alive.lock();
        if let Some(change) = change {
            let changed = settings.with(change)?;
            match &*state {
                SocketState::Connected(connection) => {
                    changed.apply(&connection.stream).map_err(Error::from)?;
                }
                // No host socket exists; the connection takes the record when it completes.
                SocketState::Created(_) | SocketState::Connecting | SocketState::Failed(_) => {}
            }
            *settings = changed;
        }
        Ok(settings.effective())
    }

    fn buffer_size(
        &self,
        handle: ResourceHandle,
        buffer: SocketBuffer,
        requested: Option<ByteCount>,
    ) -> Result<ByteCount, Error> {
        let socket = self.tcp(handle)?;
        let state = socket.state.lock();
        let mut settings = socket.buffer_sizes.lock();
        if let Some(requested) = requested {
            let changed = settings.with(buffer, requested)?;
            match &*state {
                SocketState::Connected(connection) => {
                    changed.apply(&connection.stream).map_err(Error::from)?;
                }
                // No host socket exists; the connection takes the record when it completes.
                SocketState::Created(_) | SocketState::Connecting | SocketState::Failed(_) => {}
            }
            *settings = changed;
        }
        Ok(settings.effective(buffer))
    }

    fn has_resolved_address(&self, address: std::net::IpAddr) -> bool {
        if self.resolved.contains(&address) {
            return true;
        }
        match address {
            std::net::IpAddr::V4(address) => self
                .resolved
                .contains(&std::net::IpAddr::V6(address.to_ipv6_mapped())),
            std::net::IpAddr::V6(address) => address
                .to_ipv4_mapped()
                .is_some_and(|address| self.resolved.contains(&std::net::IpAddr::V4(address))),
        }
    }

    fn connect(
        &mut self,
        bindings: &dyn ResourceOwner,
        handle: ResourceHandle,
        network: ResourceHandle,
        destination: std::net::SocketAddr,
    ) -> Result<Response, Error> {
        if !matches!(self.entries.get(&network), Some(Resource::Network)) {
            return Err(Error::InvalidHandle(network));
        }
        let state = self.tcp(handle)?.state.clone();
        {
            let current = state.lock();
            match &*current {
                SocketState::Created(family)
                    if matches!(
                        (family, destination),
                        (AddressFamily::V4, std::net::SocketAddr::V4(_))
                            | (AddressFamily::V6, std::net::SocketAddr::V6(_))
                    ) => {}
                SocketState::Created(_) => {
                    return Err(Error::InvalidState(
                        "address family differs from socket family",
                    ))
                }
                SocketState::Connecting | SocketState::Connected(_) | SocketState::Failed(_) => {
                    return Err(Error::InvalidState("connect already started"))
                }
            }
        }
        let policy = bindings
            .runtime()
            .ok_or(Error::Unsupported("outbound connect without reactor"))?
            .egress
            .clone();
        let reach = bindings.reach();
        policy
            .check_socket(
                destination,
                isoplane_sandbox::wasm_sandbox::network::Reach {
                    allowlist: if self.has_resolved_address(destination.ip()) {
                        None
                    } else {
                        reach.allowlist
                    },
                    exceptions: reach.exceptions,
                },
            )
            .map_err(|reason| Error::Denied(reason.to_string()))?;
        *state.lock() = SocketState::Connecting;
        self.start_connect(bindings, handle, destination)?;
        Ok(Response::Done)
    }

    /// Begins an authorized connect on the reactor, or defers it until the
    /// guest polls the socket while the dispatch has a future to spare.
    fn start_connect(
        &mut self,
        bindings: &dyn ResourceOwner,
        handle: ResourceHandle,
        destination: std::net::SocketAddr,
    ) -> Result<(), Error> {
        let runtime = bindings
            .runtime()
            .ok_or(Error::Unsupported("outbound connect without reactor"))?
            .clone();
        let policy = runtime.egress.clone();
        let owner = bindings.connection_owner().map_err(Error::from)?;
        let socket = self.tcp(handle)?;
        let state = socket.state.clone();
        let no_delay = socket.no_delay.clone();
        let keep_alive = socket.keep_alive.clone();
        let buffer_sizes = socket.buffer_sizes.clone();
        let Ok(ticket) = runtime
            .operations
            .reserve(OperationKind::Task, "socket_call")
        else {
            if let Some(Resource::Socket(socket)) = self.entries.get_mut(&handle) {
                socket.deferred = Some(destination);
            }
            return Ok(());
        };

        let completion = runtime.clone();
        let tenant = bindings.tenant().to_owned();
        let instance = bindings.instance();
        let task = runtime.spawn(async move {
            let result = async {
                // In progress, behind the instance's earlier attempts, until the
                // connection is established or fails.
                let attempt = policy.begin_connect(owner).await.map_err(Error::from)?;
                let stream = attempt.connect(destination).await.map_err(Error::from)?;
                Ok(Connection::new(
                    Arc::new(stream),
                    attempt.established(),
                ))
            }
            .await;
            {
                let mut current = state.lock();
                if !matches!(*current, SocketState::Connecting) {
                    return;
                }
                *current = match result {
                    Ok(connection) => match connection
                        .stream
                        .set_nodelay(no_delay.load(Ordering::Relaxed))
                        .and_then(|()| keep_alive.lock().apply(&connection.stream))
                        .and_then(|()| buffer_sizes.lock().apply(&connection.stream))
                    {
                        Ok(()) => SocketState::Connected(Arc::new(connection)),
                        Err(error) => SocketState::Failed(Error::from(error)),
                    },
                    Err(error) => SocketState::Failed(error),
                };
                if let SocketState::Failed(error) = &*current {
                    #[cfg(any(test, feature = "test-util"))]
                    if matches!(error, Error::Denied(_)) {
                        completion.record_denial();
                    }
                    tracing::warn!(%tenant, %instance, %destination, %error, "outbound TCP connect failed");
                }
            }
            completion.operations.complete(ticket, ResultRecord::Ok(Vec::new()));
        });
        if let Some(Resource::Socket(socket)) = self.entries.get_mut(&handle) {
            socket.task = Some(ReactorWork::attach(&runtime, ticket, task));
        }
        Ok(())
    }
}

#[cfg(test)]
mod timer_tests {
    use super::*;
    use isoplane_contracts::guest::native_io::DurationNanos;

    fn resources(handles: usize) -> (Resources, CellBindings) {
        (
            Resources::new(ResourceLimits {
                handles: ResourceCount(handles),
            }),
            CellBindings::new(super::super::tests::ctx()),
        )
    }

    fn created(resources: &mut Resources, bindings: &CellBindings) -> ResourceHandle {
        match resources
            .call(Request::Timer(DurationNanos(0)), bindings)
            .expect("an available resource slot must accept a ready pollable")
        {
            Response::Handle(handle) => handle,
            response => panic!("pollable allocation returned an unexpected result: {response:?}"),
        }
    }

    use super::super::tests::{reactor_bindings, reactor_bindings_with};

    fn capped(pending_futures_per_dispatch: u32) -> isoplane_contracts::config::Limits {
        isoplane_contracts::config::Limits {
            pending_futures_per_dispatch,
            ..isoplane_contracts::config::Limits::default()
        }
    }

    /// A poll as the guest's event loop issues one: every pollable it holds
    /// plus one already ready, so the host never sees a poll that would block.
    fn poll(
        resources: &mut Resources,
        handles: &[ResourceHandle],
        bindings: &CellBindings,
    ) -> Vec<u32> {
        resources.begin_slice(tokio::time::Instant::now());
        let ready = created(resources, bindings);
        let mut list = handles.to_vec();
        list.push(ready);
        let indexes = match resources.call(Request::Poll(list), bindings) {
            Ok(Response::ReadyIndexes(indexes)) => indexes,
            other => panic!("a poll returned {other:?}"),
        };
        resources
            .call(
                Request::Drop {
                    handle: ready,
                    kind: ResourceKind::Pollable,
                },
                bindings,
            )
            .expect("the ready pollable drops");
        indexes
            .into_iter()
            .filter(|index| (*index as usize) < handles.len())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn timers_past_the_dispatch_cap_arm_their_wakes_as_earlier_ones_complete() {
        let (context, woken) = reactor_bindings_with(
            Arc::new(
                isoplane_sandbox::wasm_sandbox::network::OutboundConnections::system(
                    isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(1)
                        .expect("connection limits"),
                )
                .expect("egress policy"),
            ),
            capped(2),
        );
        let bindings = CellBindings::new(context.clone());
        let futures = context.rt.as_ref().expect("reactor").futures.clone();
        let mut resources = Resources::new(ResourceLimits {
            handles: ResourceCount(4),
        });
        resources.begin_slice(tokio::time::Instant::now());
        let mut timer = |milliseconds: u64| match resources.call(
            Request::Timer(DurationNanos(milliseconds * 1_000_000)),
            &bindings,
        ) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("a {milliseconds} ms timer returned {other:?}"),
        };
        let timers = [timer(10), timer(20), timer(30)];
        assert_eq!(
            futures.pending_total(context.instance),
            2,
            "step 1: the third timer is created without a wake while the cap is full"
        );
        assert!(
            poll(&mut resources, &timers, &bindings).is_empty(),
            "step 1: no timer is due yet"
        );
        assert_eq!(
            futures.pending_total(context.instance),
            2,
            "step 1: polling while the cap is full arms nothing more"
        );

        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            *woken.0.lock(),
            vec![context.instance],
            "step 2: the first timer wakes"
        );
        assert_eq!(
            poll(&mut resources, &timers, &bindings),
            vec![0],
            "step 2: the first timer is due and the third is armed by the poll"
        );
        assert_eq!(
            futures.pending_total(context.instance),
            2,
            "step 2: the completed wake's slot went to the third timer"
        );

        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            poll(&mut resources, &timers, &bindings),
            vec![0, 1, 2],
            "step 3: every timer is due at its own deadline"
        );
        assert_eq!(
            futures.pending_total(context.instance),
            0,
            "step 3: nothing is left armed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_connect_past_the_dispatch_cap_starts_when_a_poll_finds_a_free_future() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("a loopback listener");
        let remote = listener.local_addr().expect("the listener's address");
        let egress = Arc::new(
            isoplane_sandbox::wasm_sandbox::network::OutboundConnections::system(
                isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(1)
                    .expect("connection limits"),
            )
            .expect("egress policy")
            .with_destinations(Arc::new(super::tests::EndpointPeer(remote))),
        );
        let (context, _woken) = reactor_bindings_with(egress, capped(1));
        let bindings = CellBindings::new(context.clone());
        let futures = context.rt.as_ref().expect("reactor").futures.clone();
        let mut resources = Resources::new(ResourceLimits {
            handles: ResourceCount(6),
        });
        resources.begin_slice(tokio::time::Instant::now());
        let Ok(Response::Handle(timer)) =
            resources.call(Request::Timer(DurationNanos(10_000_000)), &bindings)
        else {
            panic!("a 10 ms timer must be created")
        };
        let Ok(Response::Handle(network)) = resources.call(Request::Network, &bindings) else {
            panic!("the network handle must be created")
        };
        let Ok(Response::Handle(socket)) =
            resources.call(Request::CreateTcp(AddressFamily::V4), &bindings)
        else {
            panic!("a socket must be created")
        };
        assert!(
            matches!(
                resources.call(
                    Request::Connect {
                        socket,
                        network,
                        destination: remote
                    },
                    &bindings
                ),
                Ok(Response::Done)
            ),
            "step 1: a connect past the cap is accepted"
        );
        assert_eq!(
            futures.pending_total(context.instance),
            1,
            "step 1: the connect is deferred rather than given a future"
        );
        assert!(
            matches!(
                resources.call(Request::FinishConnect(socket), &bindings),
                Err(Error::WouldBlock)
            ),
            "step 1: a deferred connect is in progress from the guest's side"
        );
        let Ok(Response::Handle(subscription)) =
            resources.call(Request::Subscribe(socket), &bindings)
        else {
            panic!("the socket must be subscribable")
        };
        assert!(
            poll(&mut resources, &[timer, subscription], &bindings).is_empty(),
            "step 1: polling while the cap is full leaves the connect deferred"
        );
        assert_eq!(futures.pending_total(context.instance), 1);

        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            poll(&mut resources, &[timer, subscription], &bindings),
            vec![0],
            "step 2: the timer is due and its freed slot starts the connect"
        );
        assert_eq!(
            futures.pending_total(context.instance),
            1,
            "step 2: the connect now holds the dispatch's one future"
        );
        let (_accepted, _) = listener
            .accept()
            .await
            .expect("the connect reaches the peer");
        tokio::task::yield_now().await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match resources.call(Request::FinishConnect(socket), &bindings) {
                Ok(Response::Streams { .. }) => break,
                Err(Error::WouldBlock) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "the connect never finished"
                    );
                    tokio::task::yield_now().await;
                }
                other => panic!("finishing the deferred connect returned {other:?}"),
            }
        }
    }

    /// Checks `handle` from a new slice, as a guest re-entered after time
    /// passed would.
    fn ready(resources: &mut Resources, handle: ResourceHandle, bindings: &CellBindings) -> bool {
        resources.begin_slice(tokio::time::Instant::now());
        match resources.call(Request::Ready(handle), bindings) {
            Ok(Response::Ready(ready)) => ready,
            other => panic!("a readiness check returned {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_sub_millisecond_timer_is_rounded_up_to_the_clock_quantum() {
        let (context, _woken) = reactor_bindings();
        let bindings = CellBindings::new(context.clone());
        let mut resources = Resources::new(ResourceLimits {
            handles: ResourceCount(1),
        });
        resources.begin_slice(tokio::time::Instant::now());
        let Ok(Response::Handle(timer)) =
            resources.call(Request::Timer(DurationNanos(1)), &bindings)
        else {
            panic!("a 1 ns timer must be created")
        };
        tokio::time::advance(std::time::Duration::from_micros(999)).await;
        assert!(
            !ready(&mut resources, timer, &bindings),
            "a 1 ns timer must not be due before the 1 ms quantum"
        );
        tokio::time::advance(std::time::Duration::from_micros(1)).await;
        assert!(
            ready(&mut resources, timer, &bindings),
            "a 1 ns timer must be due at the 1 ms quantum"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_outlives_the_dispatch_that_created_it() {
        let (context, woken) = reactor_bindings();
        let bindings = CellBindings::new(context.clone());
        let futures = context.rt.as_ref().expect("reactor").futures.clone();
        let mut resources = Resources::new(ResourceLimits {
            handles: ResourceCount(2),
        });
        let mut timer = |milliseconds: u64| match resources.call(
            Request::Timer(DurationNanos(milliseconds * 1_000_000)),
            &bindings,
        ) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("a {milliseconds} ms timer returned {other:?}"),
        };
        let (soon, later) = (timer(10), timer(50));
        assert!(
            !futures.end_dispatch(context.instance, 1),
            "step 1: pending timers must not count as abandoned work"
        );
        assert_eq!(
            futures.live_futures(),
            0,
            "step 1: their wakes end with the dispatch"
        );

        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        assert!(
            ready(&mut resources, soon, &bindings),
            "step 2: a timer is due once its deadline passes, though its wake ended"
        );
        assert!(
            !ready(&mut resources, later, &bindings),
            "step 2: a timer is not due before its deadline"
        );
        assert_eq!(
            futures.live_futures(),
            1,
            "step 2: checking a timer that is not yet due arms a wake for it"
        );

        tokio::time::advance(std::time::Duration::from_millis(40)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            *woken.0.lock(),
            vec![context.instance],
            "step 3: the re-armed wake must wake the instance at the deadline"
        );
        assert!(
            ready(&mut resources, later, &bindings),
            "step 3: the woken timer must be due"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_background_timer_wakes_only_background_execution() {
        let (context, woken) = reactor_bindings();
        context.begin_dispatch(0, crate::futures::INSTANCE_WORK);
        let bindings = CellBindings::new(context.clone());
        let futures = context.rt.as_ref().expect("reactor").futures.clone();

        let mut resources = Resources::new(ResourceLimits {
            handles: ResourceCount(1),
        });
        let Ok(Response::Handle(_)) =
            resources.call(Request::Timer(DurationNanos(10_000_000)), &bindings)
        else {
            panic!("a 10 ms timer must be created")
        };
        assert!(
            !futures.end_dispatch(context.instance, 1) && futures.live_futures() == 1,
            "the timer's wake is not the dispatch's, so it outlives it"
        );
        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(*woken.0.lock(), vec![context.instance]);
        assert!(
            futures.take_ready(context.instance).is_none(),
            "it gives no dispatch a slice of its own"
        );
        assert_eq!(
            futures
                .take_background_ready(context.instance)
                .map(|ready| ready.dispatch),
            Some(crate::futures::INSTANCE_WORK),
            "it retains background execution identity"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_wakes_follow_the_execution_context_installed_within_a_slice() {
        use super::super::tests::call;
        use isoplane_sandbox::wasm_sandbox::PlatformServices;
        let (context, _) = reactor_bindings();
        context.begin_dispatch(1, 2);
        let mut bindings = CellBindings::new(context.clone());
        bindings.begin_slice();
        bindings.call_sync(call("native_io_dispatch", &[], [1, 0, 0]));
        bindings
            .native_io(Request::Timer(DurationNanos(10_000_000)))
            .expect("live owner");
        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        let ready = context
            .rt
            .as_ref()
            .expect("reactor")
            .futures
            .take_ready(context.instance)
            .expect("the timer completed");
        assert_eq!(ready.dispatch, 1);
        context.end_dispatch(1);
        assert!(matches!(
            bindings.native_io(Request::Timer(DurationNanos(1))),
            Err(Error::Denied(_))
        ));
        bindings.call_sync(call(
            "native_io_dispatch",
            &[],
            [crate::futures::INSTANCE_WORK, 0, 0],
        ));
        bindings
            .native_io(Request::Timer(DurationNanos(10_000_000)))
            .expect("detached work between background slices");
        assert_eq!(
            context
                .rt
                .as_ref()
                .expect("reactor")
                .futures
                .pending_of_dispatch(
                    context.instance,
                    crate::futures::INSTANCE_WORK,
                    isoplane_contracts::guest::native_io::canonical::POLL_IMPORT
                )
                .len(),
            1
        );
        bindings.begin_slice();
        assert!(bindings.native_io(Request::Timer(DurationNanos(1))).is_ok());
    }

    #[test]
    fn cancellation_refuses_new_deadlines_but_allows_polling_and_disposal() {
        use isoplane_sandbox::wasm_sandbox::PlatformServices;
        let context = super::super::tests::ctx();
        let mut bindings = CellBindings::new(context.clone());
        context.start_dispatch(0, 2);
        context.start_dispatch(1, 1).request_cancellation();
        bindings.begin_slice();
        bindings.call_sync(super::super::tests::call(
            "native_io_dispatch",
            &[],
            [2, 0, 0],
        ));
        assert!(
            matches!(
                bindings.native_io(Request::Timer(DurationNanos(1))),
                Err(Error::Denied(_))
            ),
            "a cancelled dispatch must not start reactor work"
        );
        let Response::Handle(timer) = bindings
            .native_io(Request::Timer(DurationNanos(0)))
            .expect("cancellation cleanup must retain nonblocking polling")
        else {
            panic!("a ready pollable must return a handle")
        };
        assert!(
            matches!(bindings.native_io(Request::Poll(vec![timer])), Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]),
            "cancellation cleanup must be able to inspect its ready pollable"
        );
        bindings
            .native_io(Request::Drop {
                handle: timer,
                kind: ResourceKind::Pollable,
            })
            .expect("a cancelled dispatch must be allowed to dispose native resources");
    }

    #[test]
    fn exhausting_native_handles_refuses_allocation_until_a_resource_is_dropped() {
        let (mut resources, bindings) = resources(1);
        let handle = created(&mut resources, &bindings);
        assert!(
            matches!(
                resources.call(Request::Timer(DurationNanos(0)), &bindings),
                Err(Error::ResourceLimit)
            ),
            "a second pollable must exceed the instance's one-handle budget"
        );
        resources
            .call(
                Request::Drop {
                    handle,
                    kind: ResourceKind::Pollable,
                },
                &bindings,
            )
            .expect("the owner must release its pollable");
        let replacement = created(&mut resources, &bindings);
        assert_ne!(
            handle, replacement,
            "a dropped handle must never alias a replacement pollable"
        );
    }

    #[test]
    fn another_instances_pollable_handle_has_no_authority() {
        let (mut first, bindings) = resources(1);
        let handle = created(&mut first, &bindings);
        let (mut second, second_bindings) = resources(1);
        assert!(
            matches!(second.call(Request::Ready(handle), &second_bindings), Err(Error::InvalidHandle(received)) if received == handle),
            "another instance's pollable must not resolve in this instance"
        );
    }

    /// A subscription to a socket not yet connecting: unready, and needing no
    /// reactor to stay so.
    fn unready(resources: &mut Resources, bindings: &CellBindings) -> ResourceHandle {
        let socket = match resources.call(
            Request::CreateTcp(isoplane_contracts::guest::native_io::AddressFamily::V4),
            bindings,
        ) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("creating a socket returned {other:?}"),
        };
        match resources.call(Request::Subscribe(socket), bindings) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("subscribing to a socket returned {other:?}"),
        }
    }

    #[test]
    fn an_unready_poll_refuses_synchronous_waiting() {
        let (mut resources, bindings) = resources(2);
        let handle = unready(&mut resources, &bindings);
        assert!(
            matches!(
                resources.call(Request::Poll(vec![handle]), &bindings),
                Err(Error::Unsupported(_))
            ),
            "a poll with no ready resource must refuse synchronous waiting"
        );
    }

    #[test]
    fn polling_returns_only_the_indexes_of_ready_resources() {
        let (mut resources, bindings) = resources(3);
        let pending = unready(&mut resources, &bindings);
        let ready = resources
            .insert(Resource::Timer(Timer {
                deadline: None,
                wake: None,
            }))
            .expect("the ready test pollable must fit");
        let Response::ReadyIndexes(indexes) = resources
            .call(Request::Poll(vec![pending, ready]), &bindings)
            .expect("polling with a ready resource must return")
        else {
            panic!("polling must return ready indexes")
        };
        assert_eq!(
            indexes,
            vec![1],
            "poll must report the ready input index without reporting pending resources"
        );
    }

    #[cfg(feature = "rust-guests")]
    #[tokio::test(start_paused = true)]
    async fn native_timers_and_deadline_futures_share_one_limit() {
        use isoplane_sandbox::wasm_sandbox::{GuestImport, PlatformServices};

        let (context, _woken) = reactor_bindings();
        let futures = context.rt.as_ref().expect("reactor").futures.clone();
        let mut bindings = CellBindings::new(context.clone());
        let deadline = |bindings: &mut CellBindings| {
            bindings.call_future(GuestImport {
                import: DEADLINE_IMPORT,
                payload: &[],
                scalars: [1_000, 0, 0],
            })
        };
        for _ in 1..isoplane_contracts::guest::native_io::MAX_TIMERS {
            bindings
                .native_io(Request::Timer(DurationNanos(0)))
                .expect("a native timer within the limit");
        }
        deadline(&mut bindings);
        assert_eq!(
            futures.pending_for_import(context.instance, DEADLINE_IMPORT),
            1,
            "a deadline future takes the last timer"
        );
        assert!(
            matches!(
                bindings.native_io(Request::Timer(DurationNanos(0))),
                Err(Error::ResourceLimit)
            ),
            "a native timer past the limit is refused"
        );
        deadline(&mut bindings);
        assert_eq!(
            futures.pending_for_import(context.instance, DEADLINE_IMPORT),
            1,
            "a deadline future past the limit is settled as denied"
        );
    }
}
