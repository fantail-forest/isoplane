use crate::execution_engine::{
    accounting::{
        reactor::{Attribution, TaskUsage},
        ApplicationUsage,
    },
    background::BackgroundSignals,
    callbacks::CompletionPort,
    operations::InstanceOperations,
};
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::DispatchScope;
use isoplane_sandbox::wasm_sandbox::{InstancePlatform, OperationContext};
use std::sync::{Arc, Weak};

#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::{Count, ExecutionMetrics};
use crate::execution_engine::operations::PendingOperations;
use crate::execution_engine::state::{BackgroundTurn, ReadyWork, ScheduleResult};
use isoplane_sandbox::wasm_sandbox::OperationServices;

/// How a completed host future gets back to an execution-pool thread.
pub trait ReadySignal: Send + Sync + 'static {
    fn wake(&self, ready: ReadyWork) -> ScheduleResult;
    fn schedule_background(&self, turn: BackgroundTurn) -> ScheduleResult {
        self.wake(ReadyWork::Background(turn))
    }
}

/// Bound to one instance. A retained callback can request a turn but
/// cannot consume the allowance or choose when the turn runs.
pub(in crate::execution_engine) trait RequestBackgroundTurn:
    Send + Sync + 'static
{
    fn request_turn(&self) -> bool;
}

/// The host lends the sandbox an operation context for just one generation.
/// The reactor, pending operations and scheduler are fixed when a host starts.
pub struct OperationRuntime {
    services: Arc<OperationServices>,
    futures: Arc<PendingOperations>,
    #[cfg(any(test, feature = "test-util"))]
    metrics: Arc<ExecutionMetrics>,
    wake: Arc<dyn ReadySignal>,
    reactor: tokio::runtime::Handle,
}

/// The resident's account and metering fixed at activation. The guest can
/// only report through the narrower port bound to one of its dispatches.
pub(super) struct ResidentOperations {
    host: Arc<OperationRuntime>,
    account: InstanceOperations,
    meters: Arc<ApplicationUsage>,
    instance: InstanceId,
}

impl ResidentOperations {
    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn host(&self) -> &Arc<OperationRuntime> {
        &self.host
    }

    pub(super) fn has_runnable(&self) -> bool {
        self.host.futures.has_runnable(self.instance)
    }

    pub(super) fn has_retained(&self) -> bool {
        self.host.futures.pending_total(self.instance) > 0
            || self.host.futures.has_background_ready(self.instance)
    }

    pub(super) fn connections(&self) -> u64 {
        self.host.services.instance_connections(self.instance)
    }

    /// Retained operations keep their generation and allowance across idle periods.
    pub(super) fn retained(
        &self,
        turn: Weak<dyn RequestBackgroundTurn>,
        attribution: Attribution,
    ) -> Option<OperationContext> {
        let port = CompletionPort::retained(self.account.retained()?, self.host.wake.clone(), turn);
        Some(self.host.context(
            port,
            TaskUsage::new(self.meters.clone(), attribution),
            Default::default(),
        ))
    }

    pub(super) fn bind(
        &self,
        scope: &DispatchScope,
        attribution: Attribution,
    ) -> Option<(OperationContext, Arc<CompletionPort>)> {
        let port = CompletionPort::new(self.account.request(scope.id())?, self.host.wake.clone());
        let work = self.host.context(
            port.clone(),
            TaskUsage::new(self.meters.clone(), attribution),
            scope.lifetime(),
        );
        Some((work, port))
    }
}

impl OperationRuntime {
    pub(in crate::execution_engine) fn new(
        services: Arc<OperationServices>,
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

    pub(super) fn release_instance(&self, instance: InstanceId) {
        self.futures.release_instance(instance);
    }

    pub(super) fn open(
        self: &Arc<Self>,
        platform: &InstancePlatform,
        requests: std::num::NonZeroU16,
        meters: Arc<ApplicationUsage>,
    ) -> ResidentOperations {
        let instance = platform.instance();
        let account = self.futures.open_instance(
            instance,
            platform.resource_limits().native_handles,
            platform.limits().pending_futures_per_dispatch,
            requests,
        );
        ResidentOperations {
            host: self.clone(),
            account,
            meters,
            instance,
        }
    }

    fn context(
        &self,
        operations: Arc<CompletionPort>,
        usage: crate::execution_engine::accounting::reactor::TaskUsage,
        lifetime: isoplane_sandbox::wasm_sandbox::NetworkLifetime,
    ) -> OperationContext {
        let context =
            self.services
                .dispatch(operations, self.reactor.clone(), Arc::new(usage), lifetime);
        #[cfg(any(test, feature = "test-util"))]
        let context = {
            let metrics = self.metrics.clone();
            context.with_denial_observer(Arc::new(move || {
                metrics.count(Count::DestinationRefusal);
            }))
        };
        context
    }
}

#[cfg(any(test, feature = "test-util"))]
impl OperationRuntime {
    pub fn for_test(
        services: Arc<OperationServices>,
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

    pub fn metrics(&self) -> crate::execution_engine::ExecutionSnapshot {
        self.metrics.snapshot()
    }
    pub(super) fn launch_refused(&self) {
        self.metrics.count(Count::LaunchRefusal);
    }

    pub fn services(&self) -> &Arc<OperationServices> {
        &self.services
    }
}
