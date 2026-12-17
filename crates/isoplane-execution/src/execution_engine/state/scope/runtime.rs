use crate::execution_engine::{
    background::{BackgroundSignals, BackgroundWork},
    callbacks::CompletionPort,
};
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::api::{OperationContext, OperationOwner};
use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::ExecutionMetrics;
use crate::execution_engine::operations::PendingOperations;
use crate::execution_engine::state::{BackgroundTurn, ReadyWork, ScheduleResult};
use isoplane_sandbox::wasm_sandbox::network::OutboundConnections;

/// How a completed host future gets back to an execution-pool thread.
pub trait ReadySignal: Send + Sync + 'static {
    fn wake(&self, ready: ReadyWork) -> ScheduleResult;
    fn schedule_background(&self, turn: BackgroundTurn) -> ScheduleResult {
        self.wake(ReadyWork::Background(turn))
    }
}

/// Host-selected services available to guest operations.
pub struct ExecutionServices {
    pub egress: Arc<OutboundConnections>,
    #[cfg(feature = "rust-guests")]
    pub fetcher: Arc<dyn isoplane_sandbox::wasm_sandbox::outbound_http::Fetcher>,
}

impl ExecutionServices {
    /// A node's services over `egress`. A host built for Rust guests also
    /// fetches HTTP over the real transport, returning inline the response
    /// bodies within the default threshold.
    pub fn new(egress: Arc<OutboundConnections>) -> Self {
        Self {
            egress,
            #[cfg(feature = "rust-guests")]
            fetcher: Arc::new(
                isoplane_sandbox::wasm_sandbox::outbound_http::OutboundHttp::new(
                    isoplane_contracts::config::DEFAULT_INLINE_RESPONSE_BYTES,
                ),
            ),
        }
    }

    /// Returns inline the fetched response bodies of at most `bytes`.
    #[cfg(feature = "rust-guests")]
    pub fn with_inline_response_bytes(mut self, bytes: usize) -> Self {
        self.fetcher =
            Arc::new(isoplane_sandbox::wasm_sandbox::outbound_http::OutboundHttp::new(bytes));
        self
    }
}

/// The host lends the sandbox an operation context for just one generation.
/// The reactor, pending operations and scheduler are fixed when a host starts.
pub struct OperationRuntime {
    services: Arc<ExecutionServices>,
    futures: Arc<PendingOperations>,
    #[cfg(any(test, feature = "test-util"))]
    metrics: Arc<ExecutionMetrics>,
    wake: Arc<dyn ReadySignal>,
    reactor: tokio::runtime::Handle,
}

impl OperationRuntime {
    pub fn new(
        services: Arc<ExecutionServices>,
        futures: Arc<PendingOperations>,
        wake: Arc<dyn ReadySignal>,
        reactor: tokio::runtime::Handle,
        #[cfg(any(test, feature = "test-util"))] metrics: Arc<ExecutionMetrics>,
    ) -> Self {
        Self {
            services,
            futures,
            wake,
            reactor,
            #[cfg(any(test, feature = "test-util"))]
            metrics,
        }
    }

    pub(super) fn background_signals(&self) -> BackgroundSignals {
        BackgroundSignals::new(
            self.wake.clone(),
            self.reactor.clone(),
            self.futures.readiness(),
        )
    }

    pub(super) fn has_runnable(&self, instance: InstanceId) -> bool {
        self.futures.has_runnable(instance)
    }

    pub(super) fn has_retained(&self, instance: InstanceId) -> bool {
        self.futures.pending_total(instance) > 0 || self.futures.has_background_ready(instance)
    }

    pub(super) fn instance_connections(&self, instance: InstanceId) -> u64 {
        self.services.egress.instance_connections(instance)
    }

    pub(super) fn release_instance(&self, instance: InstanceId) {
        self.futures.release_instance(instance);
    }

    pub(super) fn now(&self) -> tokio::time::Instant {
        isoplane_sandbox::wasm_sandbox::resources::reactor_now_on(&self.reactor)
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn fetcher(
        &self,
    ) -> Arc<dyn isoplane_sandbox::wasm_sandbox::outbound_http::Fetcher> {
        self.services.fetcher.clone()
    }

    pub(super) fn issue(
        &self,
        owner: OperationOwner,
        limit: u32,
        retained_limit: u32,
        background: Option<std::sync::Weak<BackgroundWork>>,
    ) -> Option<Arc<CompletionPort>> {
        self.futures
            .set_entry_limit(owner.instance(), retained_limit);
        CompletionPort::new(&self.futures, owner, limit, self.wake.clone(), background)
    }

    pub(super) fn context(
        &self,
        operations: Arc<CompletionPort>,
        usage: crate::execution_engine::accounting::reactor::TaskUsage,
    ) -> OperationContext {
        let context = OperationContext::new(
            self.services.egress.clone(),
            operations,
            self.reactor.clone(),
            Arc::new(usage),
        );
        #[cfg(any(test, feature = "test-util"))]
        let context = {
            let metrics = self.metrics.clone();
            context.with_denial_observer(Arc::new(move || {
                metrics
                    .egress_denials
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }))
        };
        context
    }
}

#[cfg(any(test, feature = "test-util"))]
impl OperationRuntime {
    pub fn for_test(
        services: Arc<ExecutionServices>,
        futures: Arc<PendingOperations>,
        wake: Arc<dyn ReadySignal>,
    ) -> Arc<Self> {
        Arc::new(Self::new(
            services,
            futures,
            wake,
            tokio::runtime::Handle::current(),
            Arc::new(ExecutionMetrics::new()),
        ))
    }

    pub fn futures(&self) -> &Arc<PendingOperations> {
        &self.futures
    }

    pub fn metrics(&self) -> &ExecutionMetrics {
        &self.metrics
    }

    pub fn connections(&self) -> &Arc<OutboundConnections> {
        &self.services.egress
    }
}
