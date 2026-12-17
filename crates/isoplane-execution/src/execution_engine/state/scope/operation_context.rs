use super::{dispatch::InvocationState, InstanceExecution};
use crate::execution_engine::operations::INVALID_FUTURE;
use isoplane_contracts::guest::result::{FutureError, ResultRecord};
use isoplane_sandbox::wasm_sandbox::{
    api::{ExecutionControl, InvocationControl, OperationContext, OperationId, OperationOwner},
    platform::{DispatchScope, InstancePlatform},
};
use std::sync::{atomic::Ordering, Arc};

impl InvocationControl for InvocationState {
    fn id(&self) -> u64 {
        self.id()
    }
    fn scope(&self) -> &DispatchScope {
        &self.scope
    }
    fn cancelled(&self) -> bool {
        self.cancellation().observed()
    }
}

impl ExecutionControl for InstanceExecution {
    type Work = InvocationState;
    fn platform(&self) -> &InstancePlatform {
        &self.platform
    }
    fn current(&self) -> Arc<Self::Work> {
        self.current()
    }
    fn dispatch(&self, id: u64) -> Option<Arc<Self::Work>> {
        self.dispatch(id)
    }
    fn retained(&self) -> Arc<Self::Work> {
        self.background_io.clone()
    }
    fn handoff_requested(&self) -> bool {
        crate::execution_engine::handoff_requested()
    }
    fn discard(&self, id: OperationId) {
        if let Some(rt) = &self.rt {
            rt.futures.cancel_owned(self.platform.instance, id);
        }
    }
    fn launch_refused(&self) {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(rt) = &self.rt {
            rt.metrics
                .pending_cap_rejections
                .fetch_add(1, Ordering::Relaxed);
        }
    }
    fn entering(&self) {
        let now = self
            .rt
            .as_ref()
            .map_or_else(tokio::time::Instant::now, |runtime| {
                isoplane_sandbox::wasm_sandbox::resources::reactor_now_on(&runtime.reactor)
            });
        self.begin_guest_slice(now);
    }
    fn returned(&self) {
        if let Some(cancel) = self.take_undelivered_cancellation() {
            if let Some(rt) = &self.rt {
                rt.settle_future(cancel, ResultRecord::Err(FutureError::Cancelled));
            }
        }
    }
    #[cfg(feature = "rust-guests")]
    fn fetcher(&self) -> Option<Arc<dyn isoplane_sandbox::wasm_sandbox::outbound_http::Fetcher>> {
        Some(self.rt.as_ref()?.services.fetcher.clone())
    }

    fn request_turn(&self, dispatch: u64) -> u64 {
        if dispatch == crate::execution_engine::operations::INSTANCE_WORK {
            self.background.requested.store(true, Ordering::Release);
            if let Some(rt) = self.rt.as_ref() {
                rt.wake.signal(self.platform.instance);
            }
            return 0;
        }
        if dispatch == 0 || self.dispatch(dispatch).is_none() {
            return 0;
        }
        let Some(rt) = self.rt.as_ref() else {
            return INVALID_FUTURE;
        };
        let id = rt
            .futures
            .alloc_slice_request(self.platform.instance, dispatch);
        rt.settle_future(id, ResultRecord::Ok(Vec::new()));
        id
    }

    /// Called mid-slice from the epoch callback, so it only requests: the
    /// guest sees the cancellation from its next slice (see `cancellation`).
    fn grace(&self) {
        if self.dispatch_id() == crate::execution_engine::operations::INSTANCE_WORK {
            return;
        }
        if self.current().request_cancellation() {
            tracing::debug!(
                tenant = %self.platform.tenant, instance = %self.platform.instance,
                dispatch = self.dispatch_id(),
                "dispatch entered its grace window: cancellation requested"
            );
        }
    }

    fn context_for(&self, owner: &super::dispatch::InvocationState) -> Option<OperationContext> {
        let runtime = self.rt.as_ref()?;
        let instance = self.platform.instance;
        let dispatch = owner.id();
        let operation_owner = if dispatch == crate::execution_engine::operations::INSTANCE_WORK {
            OperationOwner::Retained(instance)
        } else {
            OperationOwner::Dispatch { instance, dispatch }
        };
        runtime.futures.set_entry_limit(
            instance,
            crate::execution_engine::operations::retained_entry_limit(
                self.platform.guest_resources.native_handles,
                self.platform.limits.pending_futures_per_dispatch,
                self.requests_per_instance,
            ),
        );
        let operations = runtime.futures.bind(
            operation_owner,
            self.pending_futures_limit(dispatch),
            runtime.wake.clone(),
        )?;
        #[cfg(any(test, feature = "test-util"))]
        let metrics = runtime.metrics.clone();
        Some(OperationContext {
            egress: runtime.services.egress.clone(),
            operations,
            reactor: runtime.reactor.clone(),
            usage: Arc::new(self.reactor_usage_for(owner)),
            #[cfg(any(test, feature = "test-util"))]
            on_denial: Some(Arc::new(move || {
                metrics
                    .egress_denials
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })),
            #[cfg(not(any(test, feature = "test-util")))]
            on_denial: None,
        })
    }
}
