//! Private completion delivery for one initialization attempt. Serving
//! scheduling, guest handles and network operations never enter this table.
use super::{Destination, PendingOperations};
use crate::execution_engine::accounting::reactor::{
    Attribution, PollAccount, PollBlocked, TaskUsage,
};
use isoplane_sandbox::wasm_sandbox::{
    CaptureError, NetworkLifetime, OperationOwner, PreparationConnections, PreparationId,
    PreparationNetwork, PreparationOperations,
};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::{sync::Notify, time::Instant};

/// The attempt owns one callback generation. Only the waiter can
/// unblock its reactor tasks or retire their operation table.
struct PreparationReceiver {
    id: PreparationId,
    platform: Arc<PreparationOperations>,
    operations: Arc<PendingOperations>,
    usage: TaskUsage,
    wake: Arc<Notify>,
    polls: Arc<PreparationPolls>,
}

impl PreparationReceiver {
    fn attach(
        id: PreparationId,
        policy: &PreparationNetwork,
        connections: &PreparationConnections,
        lifetime: NetworkLifetime,
        operations: Arc<PendingOperations>,
    ) -> Result<Self, CaptureError> {
        let wake = Arc::new(Notify::new());
        let polls = Arc::new(PreparationPolls::default());
        let usage = TaskUsage::new(
            Arc::new(crate::execution_engine::accounting::ApplicationUsage::new()),
            Attribution::new(&polls),
        );
        let instance = id.instance();
        let account = operations.open(
            instance,
            super::retained_entry_limit(
                policy.native_handles,
                policy.pending_futures,
                crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            ),
        );
        let platform = account
            .authorize(
                OperationOwner::Initialization(instance),
                policy.pending_futures,
                Destination::Preparation(wake.clone()),
            )
            .ok_or(CaptureError::InvalidRequest(
                "preparation completion scope unavailable",
            ))
            .and_then(|completion| {
                PreparationOperations::open(
                    id,
                    policy,
                    connections,
                    lifetime,
                    completion,
                    Arc::new(usage.clone()),
                )
            })
            .inspect_err(|_| operations.release_instance(instance))?;
        Ok(Self {
            id,
            platform,
            operations,
            usage,
            wake,
            polls,
        })
    }

    /// Wait for the next completion, or return None when no work remains.
    async fn next_completion(&self) -> Option<crate::execution_engine::operations::Ready> {
        let _parked = self.polls.park();
        loop {
            let notified = self.wake.notified();
            if let Some(ready) = self.operations.take_initialization(self.id.instance()) {
                return Some(ready);
            }
            if self.pending_count() == 0 {
                // A completion may arrive between the first ready check and the pending check.
                return self.operations.take_initialization(self.id.instance());
            }
            notified.await;
        }
    }

    /// Active reactor-poll occupancy; time waiting for I/O is excluded.
    fn reactor_occupancy_ns(&self) -> u64 {
        self.usage.occupancy_ns()
    }

    /// Count operations whose reactor work has not completed.
    fn pending_count(&self) -> usize {
        self.operations.pending_total(self.id.instance())
    }

    fn revoke(&self) {
        if std::mem::replace(&mut self.polls.state.lock().closed, true) {
            return;
        }
        self.polls.runnable.notify_waiters();
        self.platform.revoke();
        self.operations.release_instance(self.id.instance());
        self.wake.notify_one();
    }
}

impl Drop for PreparationReceiver {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Default)]
struct PollState {
    active: usize,
    parked: bool,
    closed: bool,
    missing: bool,
}

#[derive(Default)]
struct PreparationPolls {
    state: Mutex<PollState>,
    idle: Notify,
    runnable: Notify,
}

impl PollAccount for PreparationPolls {
    fn enter(self: Arc<Self>) -> Result<(), PollBlocked> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(PollBlocked::Closed);
        }
        if state.parked {
            state.active += 1;
            return Ok(());
        }
        drop(state);
        Err(PollBlocked::Wait(Box::pin(async move {
            loop {
                let notified = self.runnable.notified();
                {
                    let state = self.state.lock();
                    if state.parked || state.closed {
                        return;
                    }
                }
                notified.await;
            }
        })))
    }

    fn leave(&self, ns: Option<u64>) {
        let mut state = self.state.lock();
        state.missing |= ns.is_none();
        state.active -= 1;
        if state.active == 0 {
            self.idle.notify_waiters();
        }
    }
}

/// Only a parked initializer advances native work. A fast DNS response
/// must not change what the initializer can capture in its issuing turn.
struct Parked<'a>(&'a PreparationPolls);

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.0.state.lock().parked = false;
    }
}

impl PreparationPolls {
    fn park(&self) -> Parked<'_> {
        self.state.lock().parked = true;
        self.runnable.notify_waiters();
        Parked(self)
    }

    async fn settle(&self) {
        loop {
            let idle = self.idle.notified();
            if self.state.lock().active == 0 {
                return;
            }
            idle.await;
        }
    }
}

/// Only the attempt's own waiter can move a result into its initializer.
pub(in crate::execution_engine) struct PreparationWaiter {
    receiver: Option<Arc<PreparationReceiver>>,
    reported: u64,
}

#[derive(Default)]
pub(in crate::execution_engine) struct ReactorUsage {
    pub occupied_ns: u64,
    pub incomplete: bool,
}

pub(in crate::execution_engine) enum PreparationEvent {
    Ready(super::Ready, ReactorUsage),
    Deadline(ReactorUsage),
    NoWake(ReactorUsage),
}

impl PendingOperations {
    pub(in crate::execution_engine) fn open_preparation(
        self: &Arc<Self>,
        network: Option<&PreparationNetwork>,
        connections: &PreparationConnections,
        lifetime: NetworkLifetime,
    ) -> Result<(PreparationId, PreparationWaiter), CaptureError> {
        let id = PreparationId::issue()?;
        let receiver = network
            .map(|policy| {
                PreparationReceiver::attach(id, policy, connections, lifetime, self.clone())
                    .map(Arc::new)
            })
            .transpose()?;
        Ok((
            id,
            PreparationWaiter {
                receiver,
                reported: 0,
            },
        ))
    }
}

impl PreparationWaiter {
    pub(in crate::execution_engine) fn operations(&self) -> Option<Arc<PreparationOperations>> {
        self.receiver
            .as_ref()
            .map(|receiver| receiver.platform.clone())
    }

    /// A ready callback may wake the waiter before its poll returns. Settle
    /// active intervals before resuming. The waiter alone owns the cursor.
    pub(in crate::execution_engine) async fn next(
        &mut self,
        deadline: Instant,
    ) -> PreparationEvent {
        let ready = tokio::time::timeout_at(deadline, async {
            let receiver = self.receiver.as_ref()?;
            let ready = receiver.next_completion().await;
            receiver.polls.settle().await;
            ready
        })
        .await;
        let usage = self.take_usage();
        if Instant::now() >= deadline || ready.is_err() {
            return PreparationEvent::Deadline(usage);
        }
        match ready {
            Ok(Some(ready)) => PreparationEvent::Ready(ready, usage),
            _ => PreparationEvent::NoWake(usage),
        }
    }

    pub(in crate::execution_engine) fn take_usage(&mut self) -> ReactorUsage {
        let Some(receiver) = &self.receiver else {
            return ReactorUsage::default();
        };
        let total = receiver.reactor_occupancy_ns();
        let occupied_ns = total.saturating_sub(std::mem::replace(&mut self.reported, total));
        ReactorUsage {
            occupied_ns,
            incomplete: receiver.polls.state.lock().missing,
        }
    }

    pub(in crate::execution_engine) async fn close(mut self) -> ReactorUsage {
        if let Some(receiver) = &self.receiver {
            receiver.revoke();
            receiver.polls.settle().await;
        }
        self.take_usage()
    }
}

impl Drop for PreparationWaiter {
    fn drop(&mut self) {
        if let Some(receiver) = &self.receiver {
            receiver.revoke();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::guest::native_io::{
        AddressFamily, DurationNanos, ResourceHandle, ResourceKind,
    };
    use isoplane_sandbox::wasm_sandbox::testing::NativeRequest;
    use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
    use isoplane_sandbox::wasm_sandbox::testing::{
        HandleRequest,
        NativeRequest::{Handle, Socket},
        SocketOperation,
    };
    use tokio::io::AsyncReadExt;

    use crate::execution_engine::state::scope::LivePlatform;

    use isoplane_contracts::{
        guest::native_io::{Error, PreparedResources, Response},
        identity::InstanceId,
    };
    use isoplane_sandbox::wasm_sandbox::{
        testing::ResourceOwner, ConnectionSettings, NetworkAuthority,
    };

    fn network_policy() -> PreparationNetwork {
        PreparationNetwork {
            tenant: "preparation-test".into(),
            allowlist: None,
            destinations: NetworkAuthority::Public {
                baseline: Default::default(),
                exceptions: vec![],
            },
            limits: Default::default(),
            native_handles: 16,
            pending_futures: 4,
            open_connections: 4,
            buffered_bytes: 1024,
        }
    }

    fn preparation(policy: PreparationNetwork) -> PreparationReceiver {
        PreparationReceiver::attach(
            PreparationId::issue().unwrap(),
            &policy,
            &NetworkAuthority::system,
            NetworkLifetime::default(),
            Arc::new(PendingOperations::new(policy.buffered_bytes)),
        )
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn each_waiter_gets_its_own_result_and_only_unreported_polls() {
        use std::{future::Future, time::Duration};
        let network = network_policy();
        let table = Arc::new(PendingOperations::new(1024));
        let (a, mut first) = table
            .open_preparation(
                Some(&network),
                &NetworkAuthority::system,
                Default::default(),
            )
            .unwrap();
        let (b, mut other) = table
            .open_preparation(
                Some(&network),
                &NetworkAuthority::system,
                Default::default(),
            )
            .unwrap();
        assert_ne!(a, b);
        let ops = first.receiver.clone().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        handle(&ops, Handle(HandleRequest::Timer(DurationNanos(1_000_000))));
        assert!(matches!(
            other.next(deadline).await,
            PreparationEvent::NoWake(_)
        ));
        let ready = first.next(deadline).await;
        let PreparationEvent::Ready(delivery, usage) = ready else {
            panic!("a timer must wake its own attempt")
        };
        assert_eq!(usage.occupied_ns, ops.reactor_occupancy_ns());
        assert_eq!(delivery.dispatch.number(), 0);
        assert_eq!(first.take_usage().occupied_ns, 0);
        let measure = || {
            let _parked = ops.polls.park();
            let mut poll = Box::pin(ops.usage.clone().measure(async {}));
            crate::execution_engine::accounting::clock::with_readings([50, 90], || {
                assert!(poll
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                    .is_ready());
            });
        };
        measure();
        assert!(matches!(
            first.next(Instant::now()).await,
            PreparationEvent::Deadline(ReactorUsage {
                occupied_ns: 40,
                ..
            })
        ));
        measure();
        assert_eq!(first.close().await.occupied_ns, 40);
        assert!(
            ops.platform
                .native_io(Handle(HandleRequest::Network))
                .is_err(),
            "revoked IO reopened its owner"
        );
        assert_eq!(other.close().await.occupied_ns, 0);
        drop(delivery);
        assert_eq!(table.live_futures(), 0);
    }

    fn handle(io: &PreparationReceiver, request: NativeRequest) -> ResourceHandle {
        match io.platform.native_io(request).unwrap() {
            Response::Handle(handle) => handle,
            other => panic!("native resource allocation returned {other:?}"),
        }
    }

    fn dispose(io: &PreparationReceiver, handle: ResourceHandle, kind: ResourceKind) {
        io.platform
            .native_io(Handle(HandleRequest::Drop { handle, kind }))
            .unwrap();
    }

    fn system_policy() -> ConnectionSettings {
        ConnectionSettings::system(
            isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(4)
                .expect("connection limits"),
        )
        .unwrap()
    }

    /// The bindings of an instance an executor has just activated, which is where a
    /// template's captured resources are restored.
    fn activated(native_handles: usize) -> (LivePlatform, Arc<PendingOperations>) {
        let futures = Arc::new(PendingOperations::new(1024));
        let runtime = crate::execution_engine::state::scope::OperationRuntime::for_test(
            Arc::new(
                isoplane_sandbox::wasm_sandbox::OperationServices::with_http(
                    system_policy(),
                    Arc::new(crate::fakes::FakeFetcher::default()),
                ),
            ),
            futures.clone(),
            Arc::new(crate::fakes::RecordingWake::default()),
        );
        let mut context = crate::fakes::instance_on(
            InstanceId(2),
            isoplane_contracts::config::Limits::default(),
            Some(runtime),
        );
        context.configure_resources(isoplane_sandbox::wasm_sandbox::GuestResourceLimits {
            native_handles,
            ..Default::default()
        });
        context.begin_dispatch(0, 1);
        (context.bindings(), futures)
    }

    fn instance_handle(bindings: &mut LivePlatform, request: NativeRequest) -> ResourceHandle {
        match bindings.native_io(request).unwrap() {
            Response::Handle(handle) => handle,
            other => panic!("native resource allocation returned {other:?}"),
        }
    }

    /// Restores `baseline` into an instance whose restoration was just
    /// refused. A table that holds anything refuses to be restored, so this
    /// succeeds only when the refusal installed nothing.
    #[track_caller]
    fn assert_refusal_installed_nothing(instance: &mut LivePlatform, baseline: &PreparedResources) {
        instance
            .restore_prepared_resources(baseline)
            .expect("a refused restoration must leave no partially installed resources");
    }

    /// A template that captured its network handle and nothing else.
    fn network_only() -> PreparedResources {
        PreparedResources {
            next_handle: 2,
            network: Some(ResourceHandle(1)),
            ready_pollables: Vec::new(),
            pending_timers: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_initialization_timer_is_captured_and_counts_from_activation() {
        let io = preparation(network_policy());
        let timer = handle(
            &io,
            Handle(HandleRequest::Timer(DurationNanos(1_000_000_000))),
        );
        tokio::time::advance(std::time::Duration::from_millis(400)).await;
        let prepared = io
            .platform
            .prepared()
            .expect("step 1: capture must accept a pending timer");
        assert_eq!(
            prepared.pending_timers,
            vec![isoplane_contracts::guest::native_io::PreparedTimer {
                handle: timer,
                remaining_ms: 600,
            }],
            "step 1: capture must record the time the timer still has to run"
        );

        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        let (mut restored, _) = activated(16);
        restored.restore_prepared_resources(&prepared).unwrap();
        // Each check is a new slice, as a guest re-entered after time passed.
        let mut ready = || {
            restored.begin_slice();
            match restored.native_io(Handle(HandleRequest::Ready(timer))) {
                Ok(Response::Ready(ready)) => ready,
                other => panic!("a readiness check returned {other:?}"),
            }
        };
        assert!(
            !ready(),
            "step 2: time before activation must not count toward the timer"
        );
        tokio::time::advance(std::time::Duration::from_millis(599)).await;
        assert!(!ready(), "step 3: the timer is not due before 600 ms");
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert!(ready(), "step 3: the timer is due 600 ms after activation");
    }

    #[tokio::test]
    async fn immediately_ready_pollables_survive_capture_without_creating_host_work() {
        let io = preparation(network_policy());
        let sentinel = handle(&io, Handle(HandleRequest::Timer(DurationNanos(0))));
        let prepared = io
            .platform
            .prepared()
            .expect("an inert ready sentinel must be representable");
        assert_eq!(
            prepared.ready_pollables,
            vec![sentinel],
            "capture must record every guest-cached ready pollable identity"
        );
        let (mut restored, futures) = activated(16);
        restored.restore_prepared_resources(&prepared).unwrap();
        assert!(
            matches!(
                restored.native_io(Handle(HandleRequest::Ready(sentinel))),
                Ok(Response::Ready(true))
            ),
            "the captured sentinel must remain immediately ready after activation"
        );
        assert_eq!(
            futures.pending_total(InstanceId(2)),
            0,
            "restoring an inert pollable must not create a timer or wake source"
        );
        assert!(
            matches!(restored.native_io(Handle(HandleRequest::Poll(vec![sentinel]))), Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]),
            "the restored sentinel must satisfy the canonical poll operation"
        );
        restored
            .native_io(Handle(HandleRequest::Drop {
                handle: sentinel,
                kind: ResourceKind::Pollable,
            }))
            .unwrap();
        assert_eq!(
            instance_handle(
                &mut restored,
                Handle(HandleRequest::Timer(DurationNanos(0)))
            )
            .0,
            prepared.next_handle,
            "disposing a captured sentinel must not permit its handle to be reused"
        );
    }

    #[tokio::test]
    async fn malformed_ready_pollable_metadata_cannot_alias_another_resource() {
        for ready_pollables in [
            vec![ResourceHandle(0)],
            vec![ResourceHandle(3)],
            vec![ResourceHandle(1)],
            vec![ResourceHandle(2), ResourceHandle(2)],
        ] {
            let (mut instance, _) = activated(16);
            let prepared = PreparedResources {
                next_handle: 3,
                network: Some(ResourceHandle(1)),
                ready_pollables,
                pending_timers: Vec::new(),
            };
            assert!(
                instance.restore_prepared_resources(&prepared).is_err(),
                "ready pollable metadata must contain only distinct in-range handles separate from network authority"
            );
            assert_refusal_installed_nothing(&mut instance, &network_only());
        }
    }

    #[tokio::test]
    async fn captured_ready_pollables_consume_the_activation_handle_budget() {
        let prepared = PreparedResources {
            next_handle: 3,
            network: Some(ResourceHandle(1)),
            ready_pollables: vec![ResourceHandle(2)],
            pending_timers: Vec::new(),
        };
        let (mut roomy, _) = activated(2);
        assert!(
            roomy.restore_prepared_resources(&prepared).is_ok(),
            "two handle slots hold the network and the ready pollable"
        );
        let (mut instance, _) = activated(1);
        assert!(
            instance.restore_prepared_resources(&prepared).is_err(),
            "network and captured ready pollables must each consume an activation handle slot"
        );
        assert_refusal_installed_nothing(&mut instance, &network_only());
    }

    #[tokio::test]
    async fn prepared_network_identity_and_retired_handles_survive_restoration() {
        let io = preparation(network_policy());
        let retired = handle(&io, Handle(HandleRequest::Timer(DurationNanos(0))));
        dispose(&io, retired, ResourceKind::Pollable);
        let network = handle(&io, Handle(HandleRequest::Network));
        let prepared = io.platform.prepared().unwrap();
        let (mut restored, _) = activated(16);
        restored.restore_prepared_resources(&prepared).unwrap();
        assert_eq!(
            instance_handle(&mut restored, Handle(HandleRequest::Network)),
            network,
            "restored guest network IDs must retain their identity"
        );
        let timer = instance_handle(
            &mut restored,
            Handle(HandleRequest::Timer(DurationNanos(0))),
        );
        assert_eq!(
            timer.0, prepared.next_handle,
            "activation must continue the captured handle sequence"
        );
        assert!(
            matches!(
                restored.native_io(Handle(HandleRequest::Ready(retired))),
                Err(Error::InvalidHandle(_))
            ),
            "a retired preparation handle must never resolve after activation"
        );
    }

    #[tokio::test]
    async fn preparation_refuses_capture_with_an_undelivered_completion() {
        let io = preparation(network_policy());
        let completion = io.platform.runtime().unwrap().callbacks();
        let ticket = completion
            .register(isoplane_sandbox::wasm_sandbox::OperationKind::Socket)
            .unwrap();
        completion.ready(
            ticket,
            Ok(isoplane_sandbox::wasm_sandbox::OperationValue::default()),
        );
        assert!(
            io.platform.prepared().is_err(),
            "capture must not abandon a completion the guest has not consumed"
        );
        assert!(
            io.next_completion().await.is_some(),
            "the retained completion must remain deliverable"
        );
        assert!(
            io.platform.prepared().is_ok(),
            "draining the completion must permit capture"
        );
    }

    #[tokio::test]
    async fn preparation_enforces_the_supplied_pending_future_budget() {
        let io = preparation(PreparationNetwork {
            pending_futures: 1,
            ..network_policy()
        });
        for _ in 0..2 {
            assert!(
                matches!(
                    io.platform
                        .native_io(Handle(HandleRequest::Timer(DurationNanos(1_000_000)))),
                    Ok(Response::Handle(_))
                ),
                "preparation accepts the timer and defers its wake past the budget"
            );
        }
        assert_eq!(
            io.operations.pending_total(io.id.instance()),
            1,
            "the budget bounds the futures preparation holds for the guest"
        );
    }

    #[tokio::test]
    async fn restoring_prepared_resources_refuses_malformed_or_reused_tables() {
        for prepared in [
            PreparedResources {
                ready_pollables: Vec::new(),
                pending_timers: Vec::new(),

                next_handle: 0,
                network: None,
            },
            PreparedResources {
                ready_pollables: Vec::new(),
                pending_timers: Vec::new(),

                next_handle: 2,
                network: Some(ResourceHandle(0)),
            },
            PreparedResources {
                ready_pollables: Vec::new(),
                pending_timers: Vec::new(),

                next_handle: 2,
                network: Some(ResourceHandle(2)),
            },
        ] {
            let (mut instance, _) = activated(16);
            assert!(
                instance.restore_prepared_resources(&prepared).is_err(),
                "invalid prepared handles must not gain authority"
            );
            assert_refusal_installed_nothing(&mut instance, &network_only());
        }
        let (mut instance, _) = activated(16);
        let retired = instance_handle(
            &mut instance,
            Handle(HandleRequest::Timer(DurationNanos(0))),
        );
        instance
            .native_io(Handle(HandleRequest::Drop {
                handle: retired,
                kind: ResourceKind::Pollable,
            }))
            .unwrap();
        assert!(
            instance
                .restore_prepared_resources(&PreparedResources::default())
                .is_err(),
            "restoring over a used table must not reset retired handle identities"
        );
    }

    #[tokio::test]
    async fn retained_native_resources_refuse_a_different_template_baseline() {
        let (mut instance, _) = activated(16);
        instance
            .restore_prepared_resources(&PreparedResources {
                ready_pollables: Vec::new(),
                pending_timers: Vec::new(),

                next_handle: 2,
                network: Some(ResourceHandle(1)),
            })
            .unwrap();
        assert!(
            instance
                .restore_prepared_resources(&PreparedResources::default())
                .is_err(),
            "a retained resource table must not accept a different template's authority"
        );
    }

    #[tokio::test]
    async fn restored_network_handles_consume_the_native_handle_budget() {
        let prepared = PreparedResources {
            ready_pollables: Vec::new(),
            pending_timers: Vec::new(),

            next_handle: 2,
            network: Some(ResourceHandle(1)),
        };
        let (mut roomy, _) = activated(1);
        assert!(
            roomy.restore_prepared_resources(&prepared).is_ok(),
            "one handle slot holds the network"
        );
        let (mut instance, _) = activated(0);
        assert!(
            instance.restore_prepared_resources(&prepared).is_err(),
            "restoring network authority must enforce the activation resource budget"
        );
        assert_refusal_installed_nothing(
            &mut instance,
            &PreparedResources {
                next_handle: 1,
                network: None,
                ready_pollables: Vec::new(),
                pending_timers: Vec::new(),
            },
        );
    }

    fn with_endpoint(address: std::net::SocketAddr) -> PreparationNetwork {
        PreparationNetwork {
            destinations: NetworkAuthority::Public {
                baseline: Default::default(),
                exceptions: vec![address],
            },
            ..network_policy()
        }
    }

    #[tokio::test]
    async fn preparation_connections_use_real_tcp_and_close_before_capture() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let destination = listener.local_addr().unwrap();
        let io = preparation(with_endpoint(destination));
        let network = handle(&io, Handle(HandleRequest::Network));
        let socket = handle(&io, Socket(SocketOperation::CreateTcp(AddressFamily::V4)));
        io.platform
            .native_io(Socket(SocketOperation::Connect {
                socket,
                network,
                destination,
            }))
            .unwrap();
        let (peer, ready) = tokio::join!(listener.accept(), io.next_completion());
        let (mut peer, _) = peer.unwrap();
        assert!(
            ready.is_some(),
            "the real connection must complete through preparation's reactor"
        );
        let Response::Streams { input, output } = io
            .platform
            .native_io(Socket(SocketOperation::FinishConnect(socket)))
            .unwrap()
        else {
            panic!("a connected socket must expose streams")
        };
        assert!(
            io.platform.prepared().is_err(),
            "capture must reject a retained connection"
        );
        dispose(&io, input, ResourceKind::Input);
        dispose(&io, output, ResourceKind::Output);
        dispose(&io, socket, ResourceKind::Tcp);
        assert!(
            io.platform.prepared().is_ok(),
            "closing all connection resources must permit capture"
        );
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), peer.read(&mut [0; 1]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            bytes, 0,
            "native connection disposal must close the real peer before capture"
        );
    }

    #[tokio::test]
    async fn preparation_obeys_application_allowlists_even_for_host_admitted_endpoints() {
        let destination = "127.0.0.1:4321".parse().unwrap();
        let io = preparation(PreparationNetwork {
            allowlist: Some(vec!["example.com".into()].into()),
            ..with_endpoint(destination)
        });
        let network = handle(&io, Handle(HandleRequest::Network));
        let socket = handle(&io, Socket(SocketOperation::CreateTcp(AddressFamily::V4)));
        assert!(
            matches!(
                io.platform.native_io(Socket(SocketOperation::Connect {
                    socket,
                    network,
                    destination
                })),
                Err(Error::Denied(_))
            ),
            "preparation must intersect host policy with the application's allowlist"
        );
        assert_eq!(
            io.pending_count(),
            0,
            "an egress refusal must not start reactor work"
        );
    }

    #[tokio::test]
    async fn dropping_preparation_cancels_its_pending_reactor_work() {
        let io = preparation(network_policy());
        handle(&io, Handle(HandleRequest::Timer(DurationNanos(u64::MAX))));
        let futures = io.operations.clone();
        drop(io);
        assert_eq!(
            futures.live_futures(),
            0,
            "failed preparation must release every pending native future"
        );
    }
    #[tokio::test]
    async fn malformed_timers_cannot_partially_restore_an_instance() {
        use isoplane_contracts::guest::native_io::{PreparedTimer, MAX_TIMERS};
        for remaining_ms in [0, u64::MAX] {
            let (mut activated, _) = activated(16);
            let prepared = PreparedResources {
                next_handle: 4,
                network: Some(ResourceHandle(1)),
                ready_pollables: vec![ResourceHandle(2)],
                pending_timers: vec![PreparedTimer {
                    handle: ResourceHandle(3),
                    remaining_ms,
                }],
            };
            assert!(activated.restore_prepared_resources(&prepared).is_err());
            assert_refusal_installed_nothing(&mut activated, &network_only());
        }
        let (mut instance, _) = activated(MAX_TIMERS + 5);
        let too_many = PreparedResources {
            next_handle: MAX_TIMERS as u32 + 3,
            network: Some(ResourceHandle(1)),
            ready_pollables: (2..MAX_TIMERS as u32 + 3).map(ResourceHandle).collect(),
            pending_timers: vec![],
        };
        assert!(instance.restore_prepared_resources(&too_many).is_err());
        assert_refusal_installed_nothing(&mut instance, &network_only());
    }
}
