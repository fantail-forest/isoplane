use std::sync::Arc;

use isoplane_contracts::guest::native_io::{Error, PreparedResources, Request, Response};
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::execution_engine::operations::PendingOperations;
use crate::execution_engine::ReadySignal;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::api::{OperationContext, OperationOwner, ResourceOwner};
use isoplane_sandbox::wasm_sandbox::network::{ConnectionOwner, OutboundConnections};
use isoplane_sandbox::wasm_sandbox::resources::{
    GuestResourceTable, ResourceCount, ResourceLimits,
};

/// Caller-established authority and budgets for one initialization run.
pub struct PreparationIoConfig {
    /// Tenant and instance attributed to all outbound connections.
    pub owner: ConnectionOwner,
    /// Host policy shared with normal application execution.
    pub egress: Arc<OutboundConnections>,
    /// Application destination restrictions, intersected with host policy.
    pub allowlist: Option<Vec<String>>,
    /// Maximum outstanding native operations.
    pub pending_futures: u32,
    /// Maximum retained native handles and resolved addresses.
    pub native_handles: usize,
    /// Maximum buffered future result bytes.
    pub buffered_bytes: usize,
}

struct PreparationWake(Notify);

impl ReadySignal for PreparationWake {
    fn wake(
        &self,
        _: crate::execution_engine::state::ReadyWork,
    ) -> crate::execution_engine::state::ScheduleResult {
        self.0.notify_one();
        crate::execution_engine::state::ScheduleResult::Queued
    }
}

/// Owns preparation's reactor work until disposal or successful capture.
pub struct PreparationIo {
    config: PreparationIoConfig,
    resources: Mutex<GuestResourceTable>,
    operations: Arc<PendingOperations>,
    usage: crate::execution_engine::accounting::reactor::TaskUsage,
    reactor: tokio::runtime::Handle,
    wake: Arc<PreparationWake>,
}

impl PreparationIo {
    /// Bind initialization to a supplied reactor and application egress policy.
    pub fn new(config: PreparationIoConfig, reactor: tokio::runtime::Handle) -> Self {
        let wake = Arc::new(PreparationWake(Notify::new()));
        let operations = Arc::new(PendingOperations::new(config.buffered_bytes));
        let usage = crate::execution_engine::accounting::reactor::TaskUsage::new(
            Arc::new(crate::execution_engine::accounting::ApplicationUsage::new()),
            crate::execution_engine::accounting::reactor::Attribution::default(),
        );
        operations.set_entry_limit(
            config.owner.instance(),
            crate::execution_engine::operations::retained_entry_limit(
                config.native_handles,
                config.pending_futures,
                crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            ),
        );
        Self {
            resources: Mutex::new(GuestResourceTable::new(
                config.owner.instance(),
                ResourceLimits {
                    handles: ResourceCount(config.native_handles),
                },
            )),
            config,
            operations,
            usage,
            reactor,
            wake,
        }
    }

    /// Perform a nonblocking native operation through the production resource table.
    /// Fixes what the guest observes of timers for the slice it is entering.
    pub fn begin_slice(&self) {
        self.resources.lock().begin_slice(
            isoplane_sandbox::wasm_sandbox::resources::reactor_now_on(&self.reactor),
        );
    }

    pub fn call(&self, request: Request) -> Result<Response, Error> {
        self.resources.lock().call(request, self)
    }

    /// Wait for the next completion, or return None when no work remains.
    pub async fn next_completion(&self) -> Option<crate::execution_engine::operations::Ready> {
        loop {
            let notified = self.wake.0.notified();
            if let Some(ready) = self.operations.take_initialization(self.instance()) {
                return Some(ready);
            }
            if self.pending_count() == 0 {
                // A completion may arrive between the first ready check and the pending check.
                return self.operations.take_initialization(self.instance());
            }
            notified.await;
        }
    }

    /// Active reactor-poll occupancy; time waiting for I/O is excluded.
    pub fn reactor_occupancy_ns(&self) -> u64 {
        self.usage.occupancy_ns()
    }

    /// Count operations whose reactor work has not completed.
    pub fn pending_count(&self) -> usize {
        self.operations.pending_total(self.instance())
    }

    /// Capture handle identity after all live I/O resources have been disposed.
    pub fn finish(&self) -> Result<PreparedResources, Error> {
        let resources = self.resources.lock();
        let prepared = resources.prepared(
            isoplane_sandbox::wasm_sandbox::resources::reactor_now_on(&self.reactor),
        )?;
        if self.operations.holds_guest_work(self.instance()) {
            return Err(Error::InvalidState(
                "initialization has undelivered native completions",
            ));
        }
        Ok(prepared)
    }
}

impl isoplane_sandbox::wasm_sandbox::api::PreparationOperations for PreparationIo {
    fn owner(&self) -> InstanceId {
        self.instance()
    }
    fn begin_slice(&self) {
        Self::begin_slice(self);
    }
    fn call(&self, request: Request) -> Result<Response, Error> {
        Self::call(self, request)
    }
    fn finish(&self) -> Result<PreparedResources, Error> {
        Self::finish(self)
    }
}

impl ResourceOwner for PreparationIo {
    fn runtime(&self) -> Option<OperationContext> {
        Some(OperationContext {
            egress: self.config.egress.clone(),
            operations: self.operations.bind(
                OperationOwner::Initialization(self.instance()),
                self.config.pending_futures,
                self.wake.clone(),
            )?,
            reactor: self.reactor.clone(),
            usage: Arc::new(self.usage.clone()),
            on_denial: None,
        })
    }
    fn tenant(&self) -> &str {
        self.config.owner.tenant()
    }
    fn instance(&self) -> InstanceId {
        self.config.owner.instance()
    }
    fn reach(&self) -> isoplane_sandbox::wasm_sandbox::network::Reach<'_> {
        isoplane_sandbox::wasm_sandbox::network::Reach {
            allowlist: self.config.allowlist.as_deref(),
            exceptions: self.config.owner.exceptions(),
        }
    }
    fn connection_owner(
        &self,
    ) -> std::io::Result<isoplane_sandbox::wasm_sandbox::network::ConnectionOwner> {
        Ok(self.config.owner.clone())
    }
}

impl Drop for PreparationIo {
    fn drop(&mut self) {
        self.resources.get_mut().revoke();
        self.operations
            .release_instance(self.config.owner.instance());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::guest::native_io::{
        AddressFamily, DurationNanos, ResourceHandle, ResourceKind,
    };
    use isoplane_contracts::guest::result::ResultRecord;
    use isoplane_sandbox::wasm_sandbox::PlatformServices;
    use tokio::io::AsyncReadExt;

    use crate::execution_engine::state::scope::LivePlatform;

    fn preparation(policy: OutboundConnections) -> PreparationIo {
        PreparationIo::new(
            PreparationIoConfig {
                owner: ConnectionOwner::new("preparation-test".into(), InstanceId(1)).unwrap(),
                egress: Arc::new(policy),
                allowlist: None,
                pending_futures: 4,
                native_handles: 16,
                buffered_bytes: 1024,
            },
            tokio::runtime::Handle::current(),
        )
    }

    fn handle(io: &PreparationIo, request: Request) -> ResourceHandle {
        match io.call(request).unwrap() {
            Response::Handle(handle) => handle,
            other => panic!("native resource allocation returned {other:?}"),
        }
    }

    fn dispose(io: &PreparationIo, handle: ResourceHandle, kind: ResourceKind) {
        io.call(Request::Drop { handle, kind }).unwrap();
    }

    fn system_policy() -> OutboundConnections {
        OutboundConnections::system(
            isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(4)
                .expect("connection limits"),
        )
        .unwrap()
    }

    /// The bindings of an instance an executor has just activated, which is where a
    /// template's captured resources are restored.
    fn activated(native_handles: usize) -> (LivePlatform, Arc<PendingOperations>) {
        let futures = Arc::new(PendingOperations::new(1024));
        let mut context = crate::fakes::instance_ctx(
            InstanceId(2),
            isoplane_contracts::config::Limits::default(),
        );
        context.rt = Some(Arc::new(
            crate::execution_engine::state::scope::OperationRuntime {
                services: Arc::new(crate::execution_engine::state::scope::ExecutionServices {
                    egress: Arc::new(system_policy()),
                    fetcher: Arc::new(crate::fakes::FakeFetcher::default()),
                }),
                futures: futures.clone(),
                metrics: Arc::new(
                    crate::execution_engine::accounting::statistics::ExecutionMetrics::new(),
                ),
                wake: Arc::new(PreparationWake(Notify::new())),
                reactor: tokio::runtime::Handle::current(),
            },
        ));
        context.configure_resources(
            isoplane_sandbox::wasm_sandbox::resources::GuestResourceLimits {
                native_handles,
                ..Default::default()
            },
        );
        (LivePlatform::new(Arc::new(context)), futures)
    }

    fn instance_handle(bindings: &mut LivePlatform, request: Request) -> ResourceHandle {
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
        let io = preparation(system_policy());
        let timer = handle(&io, Request::Timer(DurationNanos(1_000_000_000)));
        tokio::time::advance(std::time::Duration::from_millis(400)).await;
        let prepared = io
            .finish()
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
            match restored.native_io(Request::Ready(timer)) {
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
        let io = preparation(system_policy());
        let sentinel = handle(&io, Request::Timer(DurationNanos(0)));
        let prepared = io
            .finish()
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
                restored.native_io(Request::Ready(sentinel)),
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
            matches!(restored.native_io(Request::Poll(vec![sentinel])), Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]),
            "the restored sentinel must satisfy the canonical poll operation"
        );
        restored
            .native_io(Request::Drop {
                handle: sentinel,
                kind: ResourceKind::Pollable,
            })
            .unwrap();
        assert_eq!(
            instance_handle(&mut restored, Request::Timer(DurationNanos(0))).0,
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
        let io = preparation(system_policy());
        let retired = handle(&io, Request::Timer(DurationNanos(0)));
        dispose(&io, retired, ResourceKind::Pollable);
        let network = handle(&io, Request::Network);
        let prepared = io.finish().unwrap();
        let (mut restored, _) = activated(16);
        restored.restore_prepared_resources(&prepared).unwrap();
        assert_eq!(
            instance_handle(&mut restored, Request::Network),
            network,
            "restored guest network IDs must retain their identity"
        );
        let timer = instance_handle(&mut restored, Request::Timer(DurationNanos(0)));
        assert_eq!(
            timer.0, prepared.next_handle,
            "activation must continue the captured handle sequence"
        );
        assert!(
            matches!(
                restored.native_io(Request::Ready(retired)),
                Err(Error::InvalidHandle(_))
            ),
            "a retired preparation handle must never resolve after activation"
        );
    }

    #[tokio::test]
    async fn preparation_refuses_capture_with_an_undelivered_completion() {
        let io = preparation(system_policy());
        let completion = io.runtime().unwrap().operations;
        let ticket = completion
            .reserve(
                isoplane_sandbox::wasm_sandbox::api::OperationKind::Task,
                isoplane_contracts::guest::native_io::canonical::POLL_IMPORT,
            )
            .unwrap();
        completion.complete(ticket, ResultRecord::Ok(Vec::new()));
        assert!(
            io.finish().is_err(),
            "capture must not abandon a completion the guest has not consumed"
        );
        assert!(
            io.next_completion().await.is_some(),
            "the retained completion must remain deliverable"
        );
        assert!(
            io.finish().is_ok(),
            "draining the completion must permit capture"
        );
    }

    #[tokio::test]
    async fn preparation_enforces_the_supplied_pending_future_budget() {
        let mut io = preparation(system_policy());
        io.config.pending_futures = 1;
        for _ in 0..2 {
            assert!(
                matches!(
                    io.call(Request::Timer(DurationNanos(1_000_000))),
                    Ok(Response::Handle(_))
                ),
                "preparation accepts the timer and defers its wake past the budget"
            );
        }
        assert_eq!(
            io.operations.pending_total(io.instance()),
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
        let retired = instance_handle(&mut instance, Request::Timer(DurationNanos(0)));
        instance
            .native_io(Request::Drop {
                handle: retired,
                kind: ResourceKind::Pollable,
            })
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

    struct Endpoint(std::net::SocketAddr);
    impl isoplane_sandbox::wasm_sandbox::network::DestinationPolicy for Endpoint {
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

    #[tokio::test]
    async fn preparation_connections_use_real_tcp_and_close_before_capture() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let destination = listener.local_addr().unwrap();
        let io = preparation(
            OutboundConnections::system(
                isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(4)
                    .expect("connection limits"),
            )
            .unwrap()
            .with_destinations(Arc::new(Endpoint(destination))),
        );
        let network = handle(&io, Request::Network);
        let socket = handle(&io, Request::CreateTcp(AddressFamily::V4));
        io.call(Request::Connect {
            socket,
            network,
            destination,
        })
        .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        assert!(
            io.next_completion().await.is_some(),
            "the real connection must complete through preparation's reactor"
        );
        let Response::Streams { input, output } = io.call(Request::FinishConnect(socket)).unwrap()
        else {
            panic!("a connected socket must expose streams")
        };
        assert!(
            io.finish().is_err(),
            "capture must reject a retained connection"
        );
        dispose(&io, input, ResourceKind::Input);
        dispose(&io, output, ResourceKind::Output);
        dispose(&io, socket, ResourceKind::Tcp);
        assert!(
            io.finish().is_ok(),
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
        let mut io = preparation(
            OutboundConnections::system(
                isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(4)
                    .expect("connection limits"),
            )
            .unwrap()
            .with_destinations(Arc::new(Endpoint(destination))),
        );
        io.config.allowlist = Some(vec!["example.com".into()]);
        let network = handle(&io, Request::Network);
        let socket = handle(&io, Request::CreateTcp(AddressFamily::V4));
        assert!(
            matches!(
                io.call(Request::Connect {
                    socket,
                    network,
                    destination
                }),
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
        let io = preparation(system_policy());
        handle(&io, Request::Timer(DurationNanos(u64::MAX)));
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
