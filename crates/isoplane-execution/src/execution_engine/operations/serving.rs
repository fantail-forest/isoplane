//! Bind the serving host once, then issue each resident its own quota,
//! wake destination and metered completion port.
use std::sync::{Arc, Weak};

use isoplane_contracts::identity::{DispatchId, InstanceId, OperationId};
use isoplane_sandbox::wasm_sandbox::{
    NetworkLifetime, OperationContext, OperationOwner, OperationServices,
};

use super::{
    account::CompletionPort, retained_entry_limit, Destination, OperationAccount, PendingOperations,
};
use crate::execution_engine::{
    accounting::{
        reactor::{Attribution, TaskUsage},
        statistics::{Count, ExecutionMetrics},
        ApplicationUsage,
    },
    state::{BackgroundTurn, ReadySignal, RequestBackgroundTurn, ScheduleResult, WakeClass},
};

/// The host lends the sandbox an operation context for just one generation.
/// The reactor, pending operations and scheduler are fixed when a host starts.
pub struct ServingOperations {
    services: Arc<OperationServices>,
    futures: Arc<PendingOperations>,
    #[cfg(any(test, feature = "test-util"))]
    metrics: Arc<ExecutionMetrics>,
    on_denial: Arc<dyn Fn() + Send + Sync>,
    wake: Arc<dyn ReadySignal>,
    reactor: tokio::runtime::Handle,
}

/// Quotas and the account are fixed together before the first guest entry.
pub(in crate::execution_engine) struct ResidentOperations {
    host: Arc<ServingOperations>,
    account: Arc<OperationAccount>,
    meters: Arc<ApplicationUsage>,
    request_limit: u32,
    retained_limit: u32,
}

/// A resident can see its own retained activity and request one visit.
/// Neither the operation account nor its service owner is kept alive by
/// a timer or a delayed scheduling callback.
pub(in crate::execution_engine) struct RetainedSignals {
    instance: InstanceId,
    account: Weak<OperationAccount>,
    services: Weak<OperationServices>,
    wake: Arc<dyn ReadySignal>,
    reactor: tokio::runtime::Handle,
    limit: u32,
}

impl RetainedSignals {
    pub(in crate::execution_engine) fn ready(&self) -> bool {
        self.account
            .upgrade()
            .is_some_and(|a| a.has_result(WakeClass::Background))
    }

    pub(in crate::execution_engine) fn has_retained(&self) -> bool {
        self.account.upgrade().is_some_and(|a| a.has_retained())
    }

    pub(in crate::execution_engine) fn limit(&self) -> u32 {
        self.limit
    }

    pub(in crate::execution_engine) fn connections(&self) -> u64 {
        self.services
            .upgrade()
            .map_or(0, |services| services.instance_connections(self.instance))
    }

    pub(in crate::execution_engine) fn now(&self) -> tokio::time::Instant {
        let _clock = self.reactor.enter();
        tokio::time::Instant::now()
    }

    pub(in crate::execution_engine) fn schedule(&self) -> ScheduleResult {
        self.wake.schedule_background(BackgroundTurn(self.instance))
    }
}

impl ResidentOperations {
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn host(&self) -> &Arc<ServingOperations> {
        &self.host
    }

    pub(in crate::execution_engine) fn has_runnable(&self) -> bool {
        self.account.has_result(WakeClass::Foreground)
    }

    pub(in crate::execution_engine) fn background_signals(&self) -> RetainedSignals {
        RetainedSignals {
            instance: self.account.instance(),
            account: Arc::downgrade(&self.account),
            services: Arc::downgrade(&self.host.services),
            wake: self.host.wake.clone(),
            reactor: self.host.reactor.clone(),
            limit: self.retained_limit,
        }
    }

    pub(in crate::execution_engine) fn retained(
        &self,
        turn: Weak<dyn RequestBackgroundTurn>,
        attribution: Attribution,
    ) -> Option<OperationContext> {
        let port = self.account.authorize(
            OperationOwner::Retained(self.account.instance()),
            self.retained_limit,
            Destination::Serving {
                queue: self.host.wake.clone(),
                background: Some(turn),
            },
        )?;
        Some(self.context(port, attribution, NetworkLifetime::default()))
    }

    /// Only the bound port can arm the implicit cancellation. Keep that
    /// authority here and return the guest number with its dispatch context.
    pub(in crate::execution_engine) fn request(
        &self,
        dispatch: DispatchId,
        lifetime: NetworkLifetime,
        attribution: Attribution,
    ) -> Option<(OperationContext, OperationId)> {
        let port = self.request_port(dispatch)?;
        let cancellation = port.cancellation_id().unwrap_or(OperationId::NONE);
        Some((self.context(port, attribution, lifetime), cancellation))
    }

    fn request_port(&self, dispatch: DispatchId) -> Option<Arc<CompletionPort>> {
        self.account.authorize(
            OperationOwner::Dispatch {
                instance: self.account.instance(),
                dispatch,
            },
            self.request_limit,
            Destination::Serving {
                queue: self.host.wake.clone(),
                background: None,
            },
        )
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn scripted(
        &self,
        dispatch: DispatchId,
        lifetime: NetworkLifetime,
    ) -> Option<OperationContext> {
        // These fixtures supply their own control events outside GuestDispatch.
        Some(self.context(
            self.request_port(dispatch)?,
            Attribution::default(),
            lifetime,
        ))
    }

    fn context(
        &self,
        port: Arc<CompletionPort>,
        attribution: Attribution,
        lifetime: NetworkLifetime,
    ) -> OperationContext {
        self.host.services.dispatch(
            port,
            self.host.reactor.clone(),
            Arc::new(TaskUsage::new(self.meters.clone(), attribution)),
            lifetime,
            self.host.on_denial.clone(),
        )
    }
}

impl ServingOperations {
    pub(in crate::execution_engine) fn new(
        services: Arc<OperationServices>,
        futures: Arc<PendingOperations>,
        wake: Arc<dyn ReadySignal>,
        reactor: tokio::runtime::Handle,
        metrics: Arc<ExecutionMetrics>,
    ) -> Self {
        Self {
            services,
            futures,
            wake,
            reactor,
            #[cfg(any(test, feature = "test-util"))]
            metrics: metrics.clone(),
            on_denial: Arc::new(move || metrics.count(Count::DestinationRefusal)),
        }
    }

    pub(in crate::execution_engine) fn release_instance(&self, instance: InstanceId) {
        self.futures.release_instance(instance);
    }

    pub(in crate::execution_engine) fn open(
        self: &Arc<Self>,
        instance: InstanceId,
        native_handles: usize,
        request_limit: u32,
        requests: std::num::NonZeroU16,
        meters: Arc<ApplicationUsage>,
    ) -> ResidentOperations {
        let entries = retained_entry_limit(native_handles, request_limit, requests);
        ResidentOperations {
            host: self.clone(),
            account: self.futures.open(instance, entries),
            meters,
            request_limit,
            retained_limit: native_handles.min(u32::MAX as usize) as u32,
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl ServingOperations {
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
    pub(in crate::execution_engine) fn launch_refused(&self) {
        self.metrics.count(Count::LaunchRefusal);
    }

    pub fn services(&self) -> &Arc<OperationServices> {
        &self.services
    }
}
