use super::LivePlatform;
#[cfg(feature = "rust-guests")]
use isoplane_contracts::guest::imports::HostImport;
use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, Error, KeepAlive, KeepAliveChange, ResourceHandle, ResourceKind,
    Response, SocketBuffer,
};
use isoplane_contracts::identity::DispatchId;
use isoplane_sandbox::wasm_sandbox::testing::{
    ConnectedPeer, GuestResourceTable, Output, ResourceCount, ResourceLimits,
};
use isoplane_sandbox::wasm_sandbox::testing::{
    HandleRequest,
    NativeRequest::{Handle, Socket},
    SocketOperation,
};
use std::sync::Arc;
use tokio::net::TcpStream;
use {
    crate::execution_engine::operations::PendingOperations,
    isoplane_contracts::identity::InstanceId,
};
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_native_handle_budget_is_enforced_by_instance_resources() {
        for limit in [0, 2] {
            let mut context = super::super::tests::ctx();
            Arc::get_mut(&mut context)
                .expect("new context has no other owner")
                .configure_resources(isoplane_sandbox::wasm_sandbox::GuestResourceLimits {
                    native_handles: limit,
                    ..Default::default()
                });
            let bindings = context.bindings();
            let resources = context.test_platform().native_resources();
            for _ in 0..limit {
                assert!(
                    resources
                        .native_io(
                            Socket(SocketOperation::CreateTcp(AddressFamily::V4)),
                            &bindings
                        )
                        .is_ok(),
                    "configured native slots must be available"
                );
            }
            assert!(
                resources
                    .native_io(
                        Socket(SocketOperation::CreateTcp(AddressFamily::V4)),
                        &bindings
                    )
                    .is_err(),
                "the next native handle must be refused"
            );
        }
    }

    fn resources(handles: usize) -> (GuestResourceTable, LivePlatform) {
        let bindings = super::super::tests::ctx().bindings();
        (
            GuestResourceTable::new(
                bindings.instance(),
                ResourceLimits {
                    handles: ResourceCount(handles),
                },
            ),
            bindings,
        )
    }

    fn created(resources: &GuestResourceTable, bindings: &LivePlatform) -> ResourceHandle {
        match resources
            .native_io(
                Socket(SocketOperation::CreateTcp(AddressFamily::V4)),
                bindings,
            )
            .expect("an available native resource slot must accept a socket")
        {
            Response::Handle(handle) => handle,
            result => panic!("socket creation returned an unexpected result: {result:?}"),
        }
    }

    pub(super) struct EndpointPeer(pub(super) std::net::SocketAddr);

    impl isoplane_sandbox::wasm_sandbox::DestinationPolicy for EndpointPeer {
        fn authorize(
            &self,
            address: std::net::SocketAddr,
        ) -> Result<(), isoplane_sandbox::wasm_sandbox::DenyReason> {
            if address == self.0 {
                Ok(())
            } else {
                Err(isoplane_sandbox::wasm_sandbox::DenyReason::NotAllowlisted(
                    address.to_string(),
                ))
            }
        }
    }

    /// An instance's socket connected to an owned peer, with the host's
    /// stream beneath it.
    struct Connected {
        resources: GuestResourceTable,
        bindings: LivePlatform,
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
        let policy = isoplane_sandbox::wasm_sandbox::OperationServices::new(
            isoplane_sandbox::wasm_sandbox::ConnectionSettings::system(
                isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(1)
                    .expect("connection limits"),
            )
            .unwrap()
            .with_destinations(Arc::new(EndpointPeer(remote))),
        );
        let attempt = policy
            .begin_connect(
                isoplane_sandbox::wasm_sandbox::ConnectionOwner::new(
                    "tenant".into(),
                    InstanceId::fixture(1),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let stream = Arc::new(attempt.connect(remote).await.unwrap());
        let permit = attempt.established();
        let (accepted, local) = listener.accept().await.unwrap();
        let (resources, bindings) = resources(1);
        let socket = ConnectedPeer::new(stream.clone(), permit)
            .install_tcp(&resources, family)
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
            resources,
            bindings,
            socket,
            remote,
            local,
            _accepted,
            ..
        } = connected(family).await;
        for (peer, native) in [(true, remote), (false, local)] {
            let result = resources
                .native_io(
                    Socket(SocketOperation::SocketAddress { socket, peer }),
                    &bindings,
                )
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
        resources: &GuestResourceTable,
        bindings: &LivePlatform,
        socket: ResourceHandle,
        change: Option<KeepAliveChange>,
    ) -> Result<KeepAlive, Error> {
        match resources.native_io(
            Socket(SocketOperation::KeepAlive { socket, change }),
            bindings,
        )? {
            Response::KeepAlive(effective) => Ok(effective),
            response => panic!("a keep-alive request returned {response:?}"),
        }
    }

    const NANOS_PER_SEC: u64 = 1_000_000_000;

    #[tokio::test]
    async fn keep_alive_requested_on_a_connected_socket_reaches_the_host_socket_clamped() {
        use isoplane_contracts::guest::native_io::{DurationNanos, ProbeCount};
        let Connected {
            resources,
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
            keep_alive(&resources, &bindings, socket, Some(change))
                .expect("a nonzero timing must be accepted");
        }
        assert!(
            !host.keepalive().unwrap(),
            "timings alone must not start probing"
        );
        let effective = keep_alive(
            &resources,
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
                    &resources,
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
            keep_alive(&resources, &bindings, socket, None).unwrap(),
            effective,
            "a refused change must leave the settings the guest reads as they were"
        );

        keep_alive(
            &resources,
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
        let (resources, bindings) = resources(1);
        assert!(resources.idle_timers().is_none());
        let socket = created(&resources, &bindings);
        assert_eq!(
            resources
                .idle_timers()
                .expect("an idle socket arms the stop")
                .earliest_deadline,
            None
        );
        let initial = keep_alive(&resources, &bindings, socket, None)
            .expect("an unconnected socket must report its settings");
        assert!(!initial.enabled, "keep-alive must start disabled");
        for change in [
            KeepAliveChange::Enabled(true),
            KeepAliveChange::IdleTime(DurationNanos(NANOS_PER_SEC)),
        ] {
            keep_alive(&resources, &bindings, socket, Some(change))
                .expect("an unconnected socket must accept keep-alive settings");
        }
        assert_eq!(
            keep_alive(&resources, &bindings, socket, None).unwrap(),
            KeepAlive {
                enabled: true,
                idle_time: DurationNanos(10 * NANOS_PER_SEC),
                ..initial
            },
            "the socket must hold the clamped settings until it connects"
        );
    }

    fn buffer_size(
        resources: &GuestResourceTable,
        bindings: &LivePlatform,
        socket: ResourceHandle,
        buffer: SocketBuffer,
        requested: Option<u64>,
    ) -> Result<ByteCount, Error> {
        let request = Socket(SocketOperation::BufferSize {
            socket,
            buffer,
            requested: requested.map(ByteCount),
        });
        match resources.native_io(request, bindings)? {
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
            resources,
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
                &resources,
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
                &resources,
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
                    &resources,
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
            buffer_size(&resources, &bindings, socket, SocketBuffer::Receive, None),
            Ok(ByteCount(4_096)),
            "a refused size must leave the size the guest reads as it was"
        );
    }

    #[test]
    fn a_buffer_size_requested_before_connecting_is_held_for_the_connection() {
        let (resources, bindings) = resources(1);
        let socket = created(&resources, &bindings);
        let size = |buffer, requested| {
            buffer_size(&resources, &bindings, socket, buffer, requested)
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
        let (resources, bindings) = resources(1);
        let socket = created(&resources, &bindings);
        assert!(
            matches!(
                resources.native_io(
                    Socket(SocketOperation::CreateTcp(AddressFamily::V4)),
                    &bindings
                ),
                Err(Error::ResourceLimit)
            ),
            "a second socket must exceed the instance's one-handle budget"
        );
        resources
            .native_io(
                Handle(HandleRequest::Drop {
                    handle: socket,
                    kind: ResourceKind::Tcp,
                }),
                &bindings,
            )
            .expect("dropping the owned socket must release its resource slot");
        assert!(resources.idle_timers().is_none());
        let replacement = created(&resources, &bindings);
        assert_ne!(
            socket, replacement,
            "dropped handles must never alias replacement resources"
        );
    }

    #[test]
    fn a_pollable_destructor_cannot_drop_a_socket() {
        let (resources, bindings) = resources(1);
        let socket = created(&resources, &bindings);
        assert!(
            matches!(resources.native_io(Handle(HandleRequest::Drop { handle: socket, kind: ResourceKind::Pollable }), &bindings),
            Err(Error::InvalidHandle(handle)) if handle == socket),
            "readiness capability must not destroy a native socket"
        );
        assert!(
            resources
                .native_io(
                    Socket(SocketOperation::NoDelay {
                        socket,
                        enabled: None
                    }),
                    &bindings
                )
                .is_ok(),
            "a refused destructor must retain the socket"
        );
    }

    #[test]
    fn another_instances_socket_handle_has_no_authority() {
        let (first, bindings) = resources(1);
        let socket = created(&first, &bindings);
        let (second, second_bindings) = resources(1);
        assert!(
            matches!(second.native_io(Socket(SocketOperation::FinishConnect(socket)), &second_bindings), Err(Error::InvalidHandle(handle)) if handle == socket),
            "a socket handle from another instance must not resolve in this instance"
        );
    }

    #[test]
    fn a_socket_cannot_finish_a_connection_that_has_not_started() {
        let (resources, bindings) = resources(1);
        let socket = created(&resources, &bindings);
        assert!(
            matches!(
                resources.native_io(Socket(SocketOperation::FinishConnect(socket)), &bindings),
                Err(Error::InvalidState(_))
            ),
            "an unconnected socket must not manufacture stream handles"
        );
    }

    #[test]
    fn a_socket_handle_cannot_authorize_dns_resolution() {
        let (resources, bindings) = resources(2);
        let socket = created(&resources, &bindings);
        assert!(
            matches!(resources.native_io(Socket(SocketOperation::Resolve { network: socket, name: "example.test".into() }), &bindings), Err(Error::InvalidHandle(handle)) if handle == socket),
            "DNS must require the instance's network authority"
        );
    }

    #[test]
    fn a_socket_pollable_cannot_authorize_a_stream_send() {
        let (resources, bindings) = resources(2);
        let socket = created(&resources, &bindings);
        let Response::Handle(pollable) = resources
            .native_io(Handle(HandleRequest::Subscribe(socket)), &bindings)
            .expect("an owned socket must permit a subscription")
        else {
            panic!("a subscription must return its handle")
        };
        assert!(
            matches!(
                resources.native_io(
                    Socket(SocketOperation::TrySend {
                        pollables: vec![pollable],
                        bytes: vec![1]
                    }),
                    &bindings
                ),
                Err(Error::InvalidState(_))
            ),
            "only a connected output stream's pollable may authorize sending bytes"
        );
    }

    #[test]
    fn a_socket_refuses_a_destination_from_another_address_family() {
        let (resources, bindings) = resources(2);
        let socket = created(&resources, &bindings);
        let Response::Handle(network) = resources
            .native_io(Handle(HandleRequest::Network), &bindings)
            .expect("the instance must acquire network authority")
        else {
            panic!("network creation must return its handle")
        };
        assert!(
            matches!(
                resources.native_io(
                    Socket(SocketOperation::Connect {
                        socket,
                        network,
                        destination: "[::1]:443".parse().expect("the IPv6 endpoint must parse")
                    }),
                    &bindings
                ),
                Err(Error::InvalidState(_))
            ),
            "an IPv4 socket must reject an IPv6 destination before reactor work starts"
        );
    }

    #[test]
    fn an_unready_poll_returns_an_explicit_refusal_instead_of_waiting() {
        let (resources, bindings) = resources(2);
        let socket = created(&resources, &bindings);
        let Response::Handle(subscription) = resources
            .native_io(Handle(HandleRequest::Subscribe(socket)), &bindings)
            .expect("an owned socket must support readiness subscription")
        else {
            panic!("subscription must return a handle")
        };
        assert!(
            matches!(
                resources.native_io(Handle(HandleRequest::Poll(vec![subscription])), &bindings),
                Err(Error::Unsupported(_))
            ),
            "a poll with no ready resource must refuse synchronous waiting"
        );
    }
}

#[cfg(test)]
mod timer_tests {
    use super::*;
    use isoplane_contracts::guest::native_io::DurationNanos;

    fn resources(handles: usize) -> (GuestResourceTable, LivePlatform) {
        let bindings = super::super::tests::ctx().bindings();
        (
            GuestResourceTable::new(
                bindings.instance(),
                ResourceLimits {
                    handles: ResourceCount(handles),
                },
            ),
            bindings,
        )
    }

    fn created(resources: &GuestResourceTable, bindings: &LivePlatform) -> ResourceHandle {
        match resources
            .native_io(Handle(HandleRequest::Timer(DurationNanos(0))), bindings)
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
        resources: &GuestResourceTable,
        handles: &[ResourceHandle],
        bindings: &LivePlatform,
    ) -> Vec<u32> {
        resources.begin_slice(tokio::time::Instant::now());
        let ready = created(resources, bindings);
        let mut list = handles.to_vec();
        list.push(ready);
        let indexes = match resources.native_io(Handle(HandleRequest::Poll(list)), bindings) {
            Ok(Response::ReadyIndexes(indexes)) => indexes,
            other => panic!("a poll returned {other:?}"),
        };
        resources
            .native_io(
                Handle(HandleRequest::Drop {
                    handle: ready,
                    kind: ResourceKind::Pollable,
                }),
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
            isoplane_sandbox::wasm_sandbox::ConnectionSettings::system(
                isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(1)
                    .expect("connection limits"),
            )
            .expect("egress policy"),
            capped(2),
        );
        let bindings = context.bindings();
        let futures = context.test_runtime().futures().clone();
        let resources = GuestResourceTable::new(
            bindings.instance(),
            ResourceLimits {
                handles: ResourceCount(4),
            },
        );
        resources.begin_slice(tokio::time::Instant::now());
        let timer = |milliseconds: u64| match resources.native_io(
            Handle(HandleRequest::Timer(DurationNanos(
                milliseconds * 1_000_000,
            ))),
            &bindings,
        ) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("a {milliseconds} ms timer returned {other:?}"),
        };
        let timers = [timer(10), timer(20), timer(30)];
        assert_eq!(
            futures.pending_total(context.instance()),
            2,
            "step 1: the third timer is created without a wake while the cap is full"
        );
        assert!(
            poll(&resources, &timers, &bindings).is_empty(),
            "step 1: no timer is due yet"
        );
        assert_eq!(
            futures.pending_total(context.instance()),
            2,
            "step 1: polling while the cap is full arms nothing more"
        );

        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            *woken.0.lock(),
            vec![context.instance()],
            "step 2: the first timer wakes"
        );
        assert_eq!(
            poll(&resources, &timers, &bindings),
            vec![0],
            "step 2: the first timer is due and the third is armed by the poll"
        );
        assert_eq!(
            futures.pending_total(context.instance()),
            2,
            "step 2: the completed wake's slot went to the third timer"
        );

        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            poll(&resources, &timers, &bindings),
            vec![0, 1, 2],
            "step 3: every timer is due at its own deadline"
        );
        assert_eq!(
            futures.pending_total(context.instance()),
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
        let egress = isoplane_sandbox::wasm_sandbox::ConnectionSettings::system(
            isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(1)
                .expect("connection limits"),
        )
        .expect("egress policy")
        .with_destinations(Arc::new(super::tests::EndpointPeer(remote)));
        let (context, _woken) = reactor_bindings_with(egress, capped(1));
        let bindings = context.bindings();
        let futures = context.test_runtime().futures().clone();
        let resources = GuestResourceTable::new(
            bindings.instance(),
            ResourceLimits {
                handles: ResourceCount(6),
            },
        );
        resources.begin_slice(tokio::time::Instant::now());
        let Ok(Response::Handle(timer)) = resources.native_io(
            Handle(HandleRequest::Timer(DurationNanos(10_000_000))),
            &bindings,
        ) else {
            panic!("a 10 ms timer must be created")
        };
        let Ok(Response::Handle(network)) =
            resources.native_io(Handle(HandleRequest::Network), &bindings)
        else {
            panic!("the network handle must be created")
        };
        let Ok(Response::Handle(socket)) = resources.native_io(
            Socket(SocketOperation::CreateTcp(AddressFamily::V4)),
            &bindings,
        ) else {
            panic!("a socket must be created")
        };
        assert!(
            matches!(
                resources.native_io(
                    Socket(SocketOperation::Connect {
                        socket,
                        network,
                        destination: remote
                    }),
                    &bindings
                ),
                Ok(Response::Done)
            ),
            "step 1: a connect past the cap is accepted"
        );
        assert_eq!(
            futures.pending_total(context.instance()),
            1,
            "step 1: the connect is deferred rather than given a future"
        );
        assert!(
            matches!(
                resources.native_io(Socket(SocketOperation::FinishConnect(socket)), &bindings),
                Err(Error::WouldBlock)
            ),
            "step 1: a deferred connect is in progress from the guest's side"
        );
        let Ok(Response::Handle(subscription)) =
            resources.native_io(Handle(HandleRequest::Subscribe(socket)), &bindings)
        else {
            panic!("the socket must be subscribable")
        };
        assert!(
            poll(&resources, &[timer, subscription], &bindings).is_empty(),
            "step 1: polling while the cap is full leaves the connect deferred"
        );
        assert_eq!(futures.pending_total(context.instance()), 1);

        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            poll(&resources, &[timer, subscription], &bindings),
            vec![0],
            "step 2: the timer is due and its freed slot starts the connect"
        );
        assert_eq!(
            futures.pending_total(context.instance()),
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
            match resources.native_io(Socket(SocketOperation::FinishConnect(socket)), &bindings) {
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
    fn ready(
        resources: &GuestResourceTable,
        handle: ResourceHandle,
        bindings: &LivePlatform,
    ) -> bool {
        resources.begin_slice(tokio::time::Instant::now());
        match resources.native_io(Handle(HandleRequest::Ready(handle)), bindings) {
            Ok(Response::Ready(ready)) => ready,
            other => panic!("a readiness check returned {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_sub_millisecond_timer_is_rounded_up_to_the_clock_quantum() {
        let (context, _woken) = reactor_bindings();
        let bindings = context.bindings();
        let resources = GuestResourceTable::new(
            bindings.instance(),
            ResourceLimits {
                handles: ResourceCount(1),
            },
        );
        resources.begin_slice(tokio::time::Instant::now());
        let Ok(Response::Handle(timer)) =
            resources.native_io(Handle(HandleRequest::Timer(DurationNanos(1))), &bindings)
        else {
            panic!("a 1 ns timer must be created")
        };
        tokio::time::advance(std::time::Duration::from_micros(999)).await;
        assert!(
            !ready(&resources, timer, &bindings),
            "a 1 ns timer must not be due before the 1 ms quantum"
        );
        tokio::time::advance(std::time::Duration::from_micros(1)).await;
        assert!(
            ready(&resources, timer, &bindings),
            "a 1 ns timer must be due at the 1 ms quantum"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_outlives_the_dispatch_that_created_it() {
        let (context, woken) = reactor_bindings();
        let bindings = context.bindings();
        let futures = context.test_runtime().futures().clone();
        let resources = GuestResourceTable::new(
            bindings.instance(),
            ResourceLimits {
                handles: ResourceCount(2),
            },
        );
        let timer = |milliseconds: u64| match resources.native_io(
            Handle(HandleRequest::Timer(DurationNanos(
                milliseconds * 1_000_000,
            ))),
            &bindings,
        ) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("a {milliseconds} ms timer returned {other:?}"),
        };
        let (soon, later) = (timer(10), timer(50));
        assert!(
            !futures.end_dispatch(context.instance(), 1),
            "step 1: pending timers must not count as abandoned work"
        );
        assert_eq!(
            futures.live_futures(),
            0,
            "step 1: their wakes end with the dispatch"
        );

        context.end_dispatch(DispatchId::from_number(1));
        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        context.begin_dispatch(20, 2);
        assert!(
            ready(&resources, soon, &bindings),
            "step 2: a timer is due once its deadline passes, though its wake ended"
        );
        assert!(
            !ready(&resources, later, &bindings),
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
            vec![context.instance()],
            "step 3: the re-armed wake must wake the instance at the deadline"
        );
        assert!(
            ready(&resources, later, &bindings),
            "step 3: the woken timer must be due"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_background_timer_wakes_only_background_execution() {
        let (context, woken) = reactor_bindings();
        context.begin_dispatch(0, crate::execution_engine::operations::INSTANCE_WORK);
        let bindings = context.bindings();
        let futures = context.test_runtime().futures().clone();

        let resources = GuestResourceTable::new(
            bindings.instance(),
            ResourceLimits {
                handles: ResourceCount(1),
            },
        );
        let Ok(Response::Handle(_)) = resources.native_io(
            Handle(HandleRequest::Timer(DurationNanos(10_000_000))),
            &bindings,
        ) else {
            panic!("a 10 ms timer must be created")
        };
        assert!(
            !futures.end_dispatch(context.instance(), 1) && futures.live_futures() == 1,
            "the timer's wake is not the dispatch's, so it outlives it"
        );
        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(*woken.0.lock(), vec![context.instance()]);
        assert!(
            futures.take_ready(context.instance()).is_none(),
            "it gives no dispatch a slice of its own"
        );
        assert_eq!(
            futures
                .take_background_ready(context.instance())
                .map(|ready| ready.dispatch.number()),
            Some(crate::execution_engine::operations::INSTANCE_WORK),
            "it retains background execution identity"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_wakes_follow_the_execution_context_installed_within_a_slice() {
        use super::super::tests::call;
        use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
        let (context, _) = reactor_bindings();
        context.begin_dispatch(1, 2);
        let mut bindings = context.bindings();
        bindings.begin_slice();
        bindings.call_sync(call("native_io_dispatch", &[], [1, 0, 0]));
        bindings
            .native_io(Handle(HandleRequest::Timer(DurationNanos(10_000_000))))
            .expect("live owner");
        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
        let ready = context
            .test_runtime()
            .futures()
            .take_ready(context.instance())
            .expect("the timer completed");
        assert_eq!(ready.dispatch.number(), 1);
        context.end_dispatch(DispatchId::from_number(1));
        assert!(matches!(
            bindings.native_io(Handle(HandleRequest::Timer(DurationNanos(1)))),
            Err(Error::Denied(_))
        ));
        bindings.call_sync(call(
            "native_io_dispatch",
            &[],
            [crate::execution_engine::operations::INSTANCE_WORK, 0, 0],
        ));
        bindings
            .native_io(Handle(HandleRequest::Timer(DurationNanos(10_000_000))))
            .expect("detached work between background slices");
        assert_eq!(
            context
                .test_runtime()
                .futures()
                .pending_of_dispatch(
                    context.instance(),
                    crate::execution_engine::operations::INSTANCE_WORK,
                    isoplane_contracts::guest::native_io::canonical::POLL_IMPORT
                )
                .len(),
            1
        );
        bindings.begin_slice();
        assert!(bindings
            .native_io(Handle(HandleRequest::Timer(DurationNanos(1))))
            .is_ok());
    }

    #[test]
    fn cancellation_refuses_new_deadlines_but_allows_polling_and_disposal() {
        use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
        let context = super::super::tests::ctx();
        let mut bindings = context.bindings();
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
                bindings.native_io(Handle(HandleRequest::Timer(DurationNanos(1)))),
                Err(Error::Denied(_))
            ),
            "a cancelled dispatch must not start reactor work"
        );
        let Response::Handle(timer) = bindings
            .native_io(Handle(HandleRequest::Timer(DurationNanos(0))))
            .expect("cancellation cleanup must retain nonblocking polling")
        else {
            panic!("a ready pollable must return a handle")
        };
        assert!(
            matches!(bindings.native_io(Handle(HandleRequest::Poll(vec![timer]))), Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]),
            "cancellation cleanup must be able to inspect its ready pollable"
        );
        bindings
            .native_io(Handle(HandleRequest::Drop {
                handle: timer,
                kind: ResourceKind::Pollable,
            }))
            .expect("a cancelled dispatch must be allowed to dispose native resources");
    }

    #[test]
    fn exhausting_native_handles_refuses_allocation_until_a_resource_is_dropped() {
        let (resources, bindings) = resources(1);
        let handle = created(&resources, &bindings);
        assert!(
            matches!(
                resources.native_io(Handle(HandleRequest::Timer(DurationNanos(0))), &bindings),
                Err(Error::ResourceLimit)
            ),
            "a second pollable must exceed the instance's one-handle budget"
        );
        resources
            .native_io(
                Handle(HandleRequest::Drop {
                    handle,
                    kind: ResourceKind::Pollable,
                }),
                &bindings,
            )
            .expect("the owner must release its pollable");
        let replacement = created(&resources, &bindings);
        assert_ne!(
            handle, replacement,
            "a dropped handle must never alias a replacement pollable"
        );
    }

    #[test]
    fn another_instances_pollable_handle_has_no_authority() {
        let (first, bindings) = resources(1);
        let handle = created(&first, &bindings);
        let (second, second_bindings) = resources(1);
        assert!(
            matches!(second.native_io(Handle(HandleRequest::Ready(handle)), &second_bindings), Err(Error::InvalidHandle(received)) if received == handle),
            "another instance's pollable must not resolve in this instance"
        );
    }

    /// A subscription to a socket not yet connecting: unready, and needing no
    /// reactor to stay so.
    fn unready(resources: &GuestResourceTable, bindings: &LivePlatform) -> ResourceHandle {
        let socket = match resources.native_io(
            Socket(SocketOperation::CreateTcp(
                isoplane_contracts::guest::native_io::AddressFamily::V4,
            )),
            bindings,
        ) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("creating a socket returned {other:?}"),
        };
        match resources.native_io(Handle(HandleRequest::Subscribe(socket)), bindings) {
            Ok(Response::Handle(handle)) => handle,
            other => panic!("subscribing to a socket returned {other:?}"),
        }
    }

    #[test]
    fn an_unready_poll_refuses_synchronous_waiting() {
        let (resources, bindings) = resources(2);
        let handle = unready(&resources, &bindings);
        assert!(
            matches!(
                resources.native_io(Handle(HandleRequest::Poll(vec![handle])), &bindings),
                Err(Error::Unsupported(_))
            ),
            "a poll with no ready resource must refuse synchronous waiting"
        );
    }

    #[test]
    fn polling_returns_only_the_indexes_of_ready_resources() {
        let (resources, bindings) = resources(3);
        let pending = unready(&resources, &bindings);
        let ready = created(&resources, &bindings);
        let Response::ReadyIndexes(indexes) = resources
            .native_io(Handle(HandleRequest::Poll(vec![pending, ready])), &bindings)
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
        use isoplane_sandbox::wasm_sandbox::testing::{GuestImport, PlatformServices};

        let (context, _woken) = reactor_bindings();
        let futures = context.test_runtime().futures().clone();
        let mut bindings = context.bindings();
        let deadline = |bindings: &mut LivePlatform| {
            bindings
                .call_future(GuestImport {
                    import: HostImport::ClockDeadlineIn,
                    payload: &[],
                    scalars: [1_000, 0, 0],
                })
                .map_or(0, isoplane_contracts::identity::OperationId::number)
        };
        for _ in 1..isoplane_contracts::guest::native_io::MAX_TIMERS {
            bindings
                .native_io(Handle(HandleRequest::Timer(DurationNanos(0))))
                .expect("a native timer within the limit");
        }
        deadline(&mut bindings);
        assert_eq!(
            futures.pending_for_import(context.instance(), HostImport::ClockDeadlineIn.name()),
            1,
            "a deadline future takes the last timer"
        );
        assert!(
            matches!(
                bindings.native_io(Handle(HandleRequest::Timer(DurationNanos(0)))),
                Err(Error::ResourceLimit)
            ),
            "a native timer past the limit is refused"
        );
        deadline(&mut bindings);
        assert_eq!(
            futures.pending_for_import(context.instance(), HostImport::ClockDeadlineIn.name()),
            1,
            "a deadline future past the limit is settled as denied"
        );
    }
}

#[cfg(test)]
mod readiness {
    use super::*;
    use crate::execution_engine::{operations::ServingOperations, state::ReadySignal};
    use crate::fakes::FakeFetcher;
    use isoplane_sandbox::wasm_sandbox::{ConnectionSettings, DestinationPolicy, Resolver};
    use parking_lot::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct NoDns;
    #[async_trait::async_trait]
    impl Resolver for NoDns {
        async fn resolve(
            &self,
            _: &str,
        ) -> Result<Vec<std::net::IpAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
            panic!("a numeric stream test must not resolve a name")
        }
    }

    struct OwnedPeer(std::net::SocketAddr);
    impl DestinationPolicy for OwnedPeer {
        fn authorize(
            &self,
            address: std::net::SocketAddr,
        ) -> Result<(), isoplane_sandbox::wasm_sandbox::DenyReason> {
            if address == self.0 {
                Ok(())
            } else {
                Err(isoplane_sandbox::wasm_sandbox::DenyReason::NotAllowlisted(
                    address.to_string(),
                ))
            }
        }
    }

    struct Wake(tokio::sync::Notify);
    impl ReadySignal for Wake {
        fn wake(
            &self,
            _: crate::execution_engine::state::ReadyWork,
        ) -> crate::execution_engine::state::ScheduleResult {
            self.0.notify_one();
            crate::execution_engine::state::ScheduleResult::Queued
        }
    }

    async fn connected() -> (
        ConnectedPeer,
        TcpStream,
        Arc<super::super::InstanceExecution>,
        Arc<Wake>,
    ) {
        connected_with(Arc::new(Wake(tokio::sync::Notify::new()))).await
    }

    async fn connected_with<W: ReadySignal>(
        wake: Arc<W>,
    ) -> (
        ConnectedPeer,
        TcpStream,
        Arc<super::super::InstanceExecution>,
        Arc<W>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the owned stream peer must bind");
        let address = listener
            .local_addr()
            .expect("the owned stream peer must have an endpoint");
        let socket = tokio::net::TcpSocket::new_v4().expect("the controlled test socket must open");
        socket
            .set_send_buffer_size(4096)
            .expect("the test must control its socket's send capacity");
        let (client, peer) = tokio::join!(socket.connect(address), listener.accept());
        let policy = isoplane_sandbox::wasm_sandbox::OperationServices::with_http(
            ConnectionSettings::new(
                Box::new(NoDns),
                isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(1)
                    .expect("connection limits"),
            )
            .with_destinations(Arc::new(OwnedPeer(address))),
            Arc::new(FakeFetcher::default()),
        );
        // The test opens the socket itself to control its send buffer, so the
        // attempt only supplies the permit.
        let permit = policy
            .begin_connect(
                isoplane_sandbox::wasm_sandbox::ConnectionOwner::new(
                    "tenant".into(),
                    InstanceId::fixture(83),
                )
                .expect("fixture owner"),
            )
            .await
            .expect("the instance must acquire its open permit")
            .established();
        let runtime = ServingOperations::for_test(
            Arc::new(policy),
            Arc::new(PendingOperations::new(1 << 20)),
            wake.clone(),
        );
        let context = crate::fakes::instance_on(
            InstanceId::fixture(83),
            isoplane_contracts::config::Limits::default(),
            Some(runtime),
        );
        context.begin_slice(1, 1);
        let state = ConnectedPeer::new(
            Arc::new(client.expect("the controlled socket must connect")),
            permit,
        );
        (
            state,
            peer.expect("the owned peer must accept").0,
            Arc::new(context),
            wake,
        )
    }

    #[tokio::test]
    async fn closing_tcp_revokes_both_streams_and_their_pending_subscriptions() {
        let (connected, mut peer, context, _) = connected().await;
        let bindings = context.bindings();
        let owner = context.instance();
        let resources = GuestResourceTable::new(
            owner,
            ResourceLimits {
                handles: ResourceCount(6),
            },
        );
        let tcp = connected
            .install_tcp(&resources, AddressFamily::V4)
            .expect("socket");
        let Ok(Response::Streams { input, output }) =
            resources.native_io(Socket(SocketOperation::FinishConnect(tcp)), &bindings)
        else {
            panic!("connected socket should yield both streams");
        };
        let mut polls = Vec::new();
        for source in [tcp, input, output] {
            let Ok(Response::Handle(handle)) =
                resources.native_io(Handle(HandleRequest::Subscribe(source)), &bindings)
            else {
                panic!("each source allows a subscription");
            };
            polls.push(handle);
        }
        assert!(matches!(
            resources.native_io(Handle(HandleRequest::Poll(vec![polls[1]])), &bindings),
            Err(Error::Unsupported(_))
        ));
        let runtime = context.test_runtime();
        assert_eq!(runtime.futures().pending_total(owner), 1);
        assert_eq!(runtime.services().instance_connections(owner), 1);
        resources
            .native_io(
                Handle(HandleRequest::Drop {
                    handle: tcp,
                    kind: ResourceKind::Tcp,
                }),
                &bindings,
            )
            .expect("close");
        assert_eq!(
            runtime.futures().pending_total(owner),
            0,
            "close must discard the outstanding read"
        );
        assert_eq!(
            runtime.services().instance_connections(owner),
            0,
            "readiness cannot retain quota after close"
        );
        for handle in polls {
            assert!(matches!(
                resources.native_io(Handle(HandleRequest::Ready(handle)), &bindings),
                Err(Error::InvalidHandle(dead)) if dead == handle
            ));
        }
        assert!(
            matches!(resources.native_io(Socket(SocketOperation::Read {stream:input,length:ByteCount(1)}),&bindings),
            Err(Error::InvalidHandle(dead)) if dead==input)
        );
        assert!(
            matches!(resources.native_io(Handle(HandleRequest::Subscribe(output)),&bindings),
            Err(Error::InvalidHandle(dead)) if dead==output)
        );
        assert!(resources.idle_timers().is_none());
        for _ in 0..6 {
            resources
                .native_io(
                    Socket(SocketOperation::CreateTcp(AddressFamily::V4)),
                    &bindings,
                )
                .expect("every retired slot must be free");
        }
        let mut byte = [0];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), peer.read(&mut byte))
            .await
            .expect("the peer must observe close")
            .expect("end of stream");
        assert_eq!(n, 0);
        assert!(!runtime.futures().has_ready(owner));
    }

    #[tokio::test]
    async fn a_rejected_poll_must_not_arm_an_earlier_valid_subscription() {
        let (state, _peer, context, _) = connected().await;
        let bindings = context.bindings();
        let owner = context.instance();
        let resources = GuestResourceTable::new(owner, ResourceLimits::default());
        let input = state.install_input(&resources).expect("input");
        let Ok(Response::Handle(subscription)) =
            resources.native_io(Handle(HandleRequest::Subscribe(input)), &bindings)
        else {
            panic!("subscribe");
        };
        let result = resources.native_io(
            Handle(HandleRequest::Poll(vec![subscription, input])),
            &bindings,
        );
        assert!(matches!(result, Err(Error::InvalidHandle(invalid)) if invalid == input));
        assert_eq!(
            context.test_runtime().futures().pending_total(owner),
            0,
            "a wrong-kind item invalidates the entire poll before any side effects"
        );
    }

    #[tokio::test]
    async fn polling_an_unreadable_input_arms_the_wake_a_blocked_read_would() {
        let (state, mut peer, context, wake) = connected().await;
        let bindings = context.bindings();
        let resources = GuestResourceTable::new(
            context.instance(),
            ResourceLimits {
                handles: ResourceCount(4),
            },
        );
        let input = state
            .install_input(&resources)
            .expect("the test input must fit its resource budget");
        let Ok(Response::Handle(subscription)) =
            resources.native_io(Handle(HandleRequest::Subscribe(input)), &bindings)
        else {
            panic!("subscribing to an input must return its pollable")
        };
        assert!(
            matches!(
                resources.native_io(Handle(HandleRequest::Poll(vec![subscription])), &bindings),
                Err(Error::Unsupported(_))
            ),
            "a poll finding nothing ready still refuses to wait synchronously"
        );
        let runtime = context.test_runtime();
        assert_eq!(
            runtime.futures().pending_total(context.instance()),
            1,
            "a zero-byte read implemented as a poll must leave the guest one readiness wake to park on"
        );
        assert!(
            matches!(
                resources.native_io(Handle(HandleRequest::Poll(vec![subscription])), &bindings),
                Err(Error::Unsupported(_))
            ) && runtime.futures().pending_total(context.instance()) == 1,
            "polling again while the wake is armed must not arm a second one"
        );
        peer.write_all(b"ping")
            .await
            .expect("the peer must deliver bytes");
        tokio::time::timeout(std::time::Duration::from_secs(60), wake.0.notified())
            .await
            .expect("the peer's bytes must wake the polling instance");
        assert!(
            runtime.futures().take_ready(context.instance()).is_some(),
            "the readable wake must belong to the polling instance"
        );
        assert!(
            matches!(
                resources.native_io(Handle(HandleRequest::Poll(vec![subscription])), &bindings),
                Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]
            ),
            "the input reads as ready once the bytes arrived"
        );
    }

    #[tokio::test]
    async fn a_full_socket_parks_one_output_wake_and_preserves_partial_send_counts() {
        let (state, mut peer, context, wake) = connected().await;
        let bindings = context.bindings();
        let mut output = state.output();
        let sent = fill_output(&mut output, &bindings);
        let runtime = context.test_runtime();
        assert_eq!(
            runtime.futures().pending_total(context.instance()),
            1,
            "backpressure must retain exactly one output readiness task"
        );
        let mut received = vec![0; sent];
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            peer.read_exact(&mut received),
        )
        .await
        .expect("the peer must drain before the test deadline")
        .expect("the peer must receive accepted bytes");
        assert!(
            received.iter().all(|byte| *byte == 0x5a),
            "partial sends must preserve every accepted byte"
        );
        tokio::time::timeout(std::time::Duration::from_secs(60), wake.0.notified())
            .await
            .expect("draining the peer must wake the blocked sender");
        assert!(
            runtime.futures().take_ready(context.instance()).is_some(),
            "the writable wake must belong to the blocked instance"
        );
        assert!(
            matches!(
                output.send(b"x", &bindings),
                Ok(Response::Capacity(ByteCount(1)))
            ),
            "a writable socket must accept the remaining byte"
        );
    }

    struct HeldWake {
        signalled: tokio::sync::Notify,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl ReadySignal for HeldWake {
        fn wake(
            &self,
            _: crate::execution_engine::state::ReadyWork,
        ) -> crate::execution_engine::state::ScheduleResult {
            let release = self.release.lock().take();
            self.signalled.notify_one();
            if let Some(release) = release {
                release
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect(
                    "the test must explicitly release the settled watcher before the hang deadline",
                );
            }
            crate::execution_engine::state::ScheduleResult::Queued
        }
    }

    fn hold_first_wake() -> (Arc<HeldWake>, std::sync::mpsc::SyncSender<()>) {
        let (release, receiver) = std::sync::mpsc::sync_channel(0);
        let wake = Arc::new(HeldWake {
            signalled: tokio::sync::Notify::new(),
            release: Mutex::new(Some(receiver)),
        });
        (wake, release)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delivered_readiness_wake_can_rearm_before_its_old_task_returns() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (wake,release)=hold_first_wake();
            let (state,mut peer,context,wake)=connected_with(wake).await;
            let bindings = context.bindings();
            let mut input = state.input();
            assert!(matches!(input.read(ByteCount(1), &bindings), Ok(Response::Bytes(bytes)) if bytes.is_empty()), "the first read must wait for the real peer");
            let old = input.watcher().expect("first watcher");
            peer.write_all(b"a").await.expect("first peer byte");
            wake.signalled.notified().await;
            let runtime = context.test_runtime();
            assert!(runtime.futures().take_ready(context.instance()).is_some(), "the first readiness result must already be deliverable");
            assert!(!old.is_finished(), "the explicit wake barrier must keep the settled watcher running");
            assert!(matches!(input.read(ByteCount(1), &bindings), Ok(Response::Bytes(bytes)) if bytes == b"a"), "the first ready read must consume the peer byte");
            assert!(matches!(input.read(ByteCount(1), &bindings), Ok(Response::Bytes(bytes)) if bytes.is_empty()), "the drained stream must wait again");
            assert_eq!(runtime.futures().pending_total(context.instance()), 1, "a drained stream must acquire a new wake even while the delivered watcher is still returning");
            peer.write_all(b"b").await.expect("second peer byte");
            wake.signalled.notified().await;
            assert!(runtime.futures().take_ready(context.instance()).is_some(), "later input must wake the rearmed stream without a timer or retry");
            assert!(matches!(input.read(ByteCount(1), &bindings), Ok(Response::Bytes(bytes)) if bytes == b"b"), "the second wake must expose the second real peer byte");
            release.send(()).expect("release old watcher");
        }).await.expect("the rearm regression must not hang");
    }

    fn fill_output(output: &mut Output, bindings: &LivePlatform) -> usize {
        let bytes = vec![0x5a; 65536];
        let mut sent = 0;
        loop {
            match output.send(&bytes, bindings) {
                Ok(Response::Capacity(count)) => {
                    assert!(
                        count.0 > 0 && count.0 <= bytes.len() as u64,
                        "a real partial send must report exactly accepted bytes"
                    );
                    sent += count.0 as usize;
                }
                Err(Error::WouldBlock) => return sent,
                result => panic!(
                    "controlled output backpressure produced an unexpected result: {result:?}"
                ),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delivered_output_wake_can_rearm_before_its_old_task_returns() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (wake,release)=hold_first_wake();
            let (state,mut peer,context,wake)=connected_with(wake).await;
            let bindings = context.bindings();
            let mut output = state.output();
            let first_bytes = fill_output(&mut output, &bindings);
            let old = output.watcher().expect("first output watcher");
            let mut received = vec![0; first_bytes];
            peer.read_exact(&mut received).await.expect("drain first output");
            wake.signalled.notified().await;
            let runtime = context.test_runtime();
            assert!(runtime.futures().take_ready(context.instance()).is_some(), "the first writable result must already be deliverable");
            assert!(!old.is_finished(), "the explicit wake barrier must keep the settled output watcher running");
            let second_bytes = fill_output(&mut output, &bindings);
            assert_eq!(runtime.futures().pending_total(context.instance()), 1, "new backpressure must acquire a new wake before the delivered output watcher returns");
            received.resize(second_bytes, 0);
            peer.read_exact(&mut received).await.expect("drain rearmed output");
            wake.signalled.notified().await;
            assert!(runtime.futures().take_ready(context.instance()).is_some(), "later peer drainage must wake the rearmed sender without a timer or retry");
            release.send(()).expect("release old output watcher");
        }).await.expect("the output rearm regression must not hang");
    }

    /// Releases a slot's host resources without guest disposal and checks that
    /// its real socket closes, its pending input is cancelled and its open
    /// permit is returned.
    async fn host_cleanup_closes_the_socket_and_returns_its_permit(
        cleanup: impl FnOnce(&crate::execution_engine::instances::fixtures::ResidentInstance),
    ) {
        use isoplane_sandbox::wasm_sandbox::testing::InstanceSource;
        use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
        let (state, mut peer, context, _) = connected().await;
        let mut bindings = context.bindings();
        let input = state
            .install_input(context.test_platform().native_resources())
            .expect("the pending input must fit the instance's resource budget");
        let result = bindings.native_io(Socket(SocketOperation::Read {
            stream: input,
            length: ByteCount(1),
        }));
        assert!(
            matches!(result, Ok(Response::Bytes(bytes)) if bytes.is_empty()),
            "an idle peer must leave a host-owned read pending"
        );
        let activator = crate::fakes::FakeActivator::new(crate::fakes::FakeBehaviour::done());
        let instance = activator
            .activate(Box::new(context.bindings()))
            .expect("the slot fixture must activate");
        let slot = crate::execution_engine::instances::fixtures::ResidentInstance::fixture(
            context.clone(),
            isoplane_sandbox::wasm_sandbox::InstanceStore::fixture(
                context.test_platform().clone(),
                instance,
            ),
        );
        let runtime = context.test_runtime().clone();
        assert_eq!(
            runtime.services().instance_connections(slot.id()),
            1,
            "the connected socket holds its instance's open permit"
        );
        cleanup(&slot);
        assert_eq!(
            runtime.futures().pending_total(slot.id()),
            0,
            "cleanup must remove native wake ownership before the reactor observes cancellation"
        );
        assert!(
            matches!(bindings.native_io(Socket(SocketOperation::Read { stream: input, length: ByteCount(1) })), Err(Error::InvalidHandle(handle)) if handle == input),
            "cleanup must invalidate every guest reference to the old input"
        );
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while runtime.services().instance_connections(slot.id()) != 0 {
                tokio::task::yield_now().await;
            }
            let mut byte = [0];
            assert_eq!(
                peer.read(&mut byte)
                    .await
                    .expect("the peer must observe cleanup"),
                0,
                "cleanup must close the actual host socket without running guest disposal"
            );
        })
        .await
        .expect("cleanup must finish before the test deadline");
    }

    #[tokio::test]
    async fn evicting_a_slot_closes_its_real_socket_and_returns_its_permit() {
        host_cleanup_closes_the_socket_and_returns_its_permit(
            crate::execution_engine::instances::fixtures::ResidentInstance::discard,
        )
        .await;
    }

    #[tokio::test]
    async fn dropping_a_pending_input_removes_its_wake_before_late_peer_data() {
        use tokio::io::AsyncWriteExt;
        let (state, mut peer, context, _) = connected().await;
        let bindings = context.bindings();
        let mut input = state.clone().input();
        assert!(
            matches!(input.read(ByteCount(1), &bindings), Ok(Response::Bytes(bytes)) if bytes.is_empty()),
            "an empty peer must arm input readiness without blocking the worker"
        );
        let runtime = context.test_runtime();
        assert_eq!(
            runtime.futures().pending_total(context.instance()),
            1,
            "the pending read must own exactly one wake"
        );
        let abort = input
            .watcher()
            .expect("the pending read must retain its task");
        drop(input);
        assert_eq!(
            runtime.futures().pending_total(context.instance()),
            0,
            "dropping input must remove its future before cancellation is processed"
        );
        peer.write_all(b"late")
            .await
            .expect("the peer may race with host cancellation");
        drop(state);
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancelled readiness task must terminate before the deadline");
        assert!(
            runtime.futures().take_ready(context.instance()).is_none(),
            "late peer data must not recreate a dropped input wake"
        );
        assert_eq!(
            runtime
                .services()
                .instance_connections(InstanceId::fixture(83)),
            0,
            "host cleanup must release the connection without managed disposal"
        );
    }

    #[tokio::test]
    async fn a_peer_reset_completes_a_pending_read_with_an_error() {
        let (state, peer, context, wake) = connected().await;
        let bindings = context.bindings();
        let mut input = state.input();
        assert!(
            matches!(input.read(ByteCount(1), &bindings), Ok(Response::Bytes(bytes)) if bytes.is_empty()),
            "a read must wait for peer input before the controlled reset"
        );
        socket2::SockRef::from(&peer)
            .set_linger(Some(std::time::Duration::ZERO))
            .expect("the test must configure an immediate peer reset");
        drop(peer);
        tokio::time::timeout(std::time::Duration::from_secs(60), wake.0.notified())
            .await
            .expect("the peer reset must wake the pending reader");
        let runtime = context.test_runtime();
        assert!(
            runtime.futures().take_ready(context.instance()).is_some(),
            "the reset wake must belong to the waiting instance"
        );
        assert!(
            matches!(
                input.read(ByteCount(1), &bindings),
                Err(Error::Connection {
                    kind: std::io::ErrorKind::ConnectionReset,
                    ..
                })
            ),
            "a reset must be delivered as an error rather than clean EOF or empty input"
        );
        drop(input);
        assert_eq!(
            runtime
                .services()
                .instance_connections(InstanceId::fixture(83)),
            0,
            "the reset connection must release quota when its last owner drops"
        );
    }
}

#[test]
fn colliding_numbers_do_not_authorize_foreign_or_retired_handles() {
    use isoplane_contracts::guest::native_io::{DurationNanos, PreparedResources};
    let a = super::tests::ctx().bindings();
    let b = crate::fakes::instance_ctx(
        InstanceId::fixture(2),
        isoplane_contracts::config::Limits::default(),
    )
    .bindings();
    let table = GuestResourceTable::new(a.instance(), ResourceLimits::default());
    let second = GuestResourceTable::new(b.instance(), ResourceLimits::default());
    let make = || Handle(HandleRequest::Timer(DurationNanos(0)));
    let Ok(Response::Handle(id)) = table.native_io(make(), &a) else {
        panic!("first allocation")
    };
    assert!(matches!(second.native_io(make(),&b),Ok(Response::Handle(other)) if other==id));
    assert!(
        matches!(table.native_io(Handle(HandleRequest::Drop{handle:id,kind:ResourceKind::Pollable}),&b),Err(Error::InvalidHandle(other)) if other==id)
    );
    assert!(matches!(
        table.native_io(Handle(HandleRequest::Ready(id)), &a),
        Ok(Response::Ready(true))
    ));
    table.revoke();
    assert!(table.native_io(make(), &a).is_err());
    assert!(table
        .restore_prepared(&PreparedResources::default(), tokio::time::Instant::now())
        .is_err());
    assert!(matches!(
        second.native_io(Handle(HandleRequest::Ready(id)), &b),
        Ok(Response::Ready(true))
    ));
}

#[tokio::test]
async fn next_address_preserves_an_answer_when_its_provenance_charge_is_refused() {
    let (context, _) = super::tests::reactor_bindings();
    let instance = context.instance();
    let bindings = context.bindings();
    let resources = GuestResourceTable::new(
        instance,
        ResourceLimits {
            handles: ResourceCount(3),
        },
    );
    let apply = |request| resources.native_io(request, &bindings);
    let Ok(Response::Handle(network)) = apply(Handle(HandleRequest::Network)) else {
        panic!("network capability")
    };
    let Ok(Response::Handle(socket)) = apply(Socket(SocketOperation::CreateTcp(AddressFamily::V4)))
    else {
        panic!("socket")
    };
    let Ok(Response::Handle(lookup)) = apply(Socket(SocketOperation::Resolve {
        network,
        name: "8.8.8.8".into(),
    })) else {
        panic!("the lookup fits without another charge");
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while context
            .test_runtime()
            .futures()
            .take_ready(instance)
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("numeric resolution must complete locally");
    assert!(matches!(
        apply(Socket(SocketOperation::NextAddress(lookup))),
        Err(Error::ResourceLimit)
    ));
    apply(Handle(HandleRequest::Drop {
        handle: socket,
        kind: ResourceKind::Tcp,
    }))
    .expect("free one handle");
    assert!(
        matches!(apply(Socket(SocketOperation::NextAddress(lookup))),Ok(Response::Address(Some(ip))) if ip.to_string()=="8.8.8.8"),
        "a refused delivery cannot consume or authorize the answer"
    );
    assert!(matches!(
        apply(Socket(SocketOperation::NextAddress(lookup))),
        Ok(Response::Address(None))
    ));
    assert!(
        matches!(
            apply(Socket(SocketOperation::CreateTcp(AddressFamily::V4))),
            Err(Error::ResourceLimit)
        ),
        "a yielded address consumes the released slot exactly once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_dispatch_stops_its_own_lookup_before_instance_teardown() {
    use isoplane_sandbox::wasm_sandbox::{
        ConnectionLimits, ConnectionSettings, DnsError, Resolver,
    };
    use tokio::sync::Notify;

    struct Waiting(Arc<Notify>, Arc<Notify>);
    struct End(Arc<Notify>);
    impl Drop for End {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    #[async_trait::async_trait]
    impl Resolver for Waiting {
        async fn resolve(&self, _: &str) -> Result<Vec<std::net::IpAddr>, DnsError> {
            let _end = End(self.1.clone());
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let started = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let service = ConnectionSettings::new(
        Box::new(Waiting(started.clone(), stopped.clone())),
        ConnectionLimits::uniform(1).unwrap(),
    );
    let (context, _) = super::tests::reactor_bindings_with(service, Default::default());
    let bindings = context.bindings();
    let resources = context.test_platform().native_resources();
    let Ok(Response::Handle(network)) =
        resources.native_io(Handle(HandleRequest::Network), &bindings)
    else {
        panic!("network capability")
    };
    let Ok(Response::Handle(lookup)) = resources.native_io(
        Socket(SocketOperation::Resolve {
            network,
            name: "held.test".into(),
        }),
        &bindings,
    ) else {
        panic!("start lookup")
    };
    let limit = std::time::Duration::from_secs(5);
    tokio::time::timeout(limit, started.notified())
        .await
        .expect("resolver must start");
    let current = context.current();
    assert!(current.request_cancellation());
    current.deliver_cancellation();
    tokio::time::timeout(limit, stopped.notified())
        .await
        .expect("cancellation must stop the active lookup");
    assert!(matches!(
        resources.native_io(Socket(SocketOperation::NextAddress(lookup)), &bindings),
        Err(Error::Connection {
            kind: std::io::ErrorKind::ConnectionAborted,
            ..
        })
    ));
    assert_eq!(
        context
            .test_runtime()
            .futures()
            .pending_total(context.instance()),
        0
    );
    let next = context.start_dispatch(1, 2);
    assert!(!next.cancellation_requested());
}
