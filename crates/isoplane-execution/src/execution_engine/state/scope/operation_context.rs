use super::{dispatch::InvocationState, InstanceExecution};
use crate::execution_engine::{callbacks::CompletionPort, operations::INSTANCE_WORK};
use isoplane_sandbox::wasm_sandbox::{
    api::{ExecutionControl, InvocationControl, OperationContext, OperationOwner},
    platform::{DispatchScope, InstancePlatform},
};
use std::sync::Arc;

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
    fn launch_refused(&self) {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(rt) = &self.rt {
            rt.metrics()
                .pending_cap_rejections
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn entering(&self) {
        let now = self
            .rt
            .as_ref()
            .map_or_else(tokio::time::Instant::now, |runtime| runtime.now());
        self.begin_guest_slice(now);
    }
    fn release(&self) {
        self.background.retire();
        self.release_native_resources();
        self.release_futures();
    }
    fn returned(&self) {
        self.current().deliver_cancellation();
    }
    #[cfg(feature = "rust-guests")]
    fn fetcher(&self) -> Option<Arc<dyn isoplane_sandbox::wasm_sandbox::outbound_http::Fetcher>> {
        Some(self.rt.as_ref()?.fetcher())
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
        let operations = self.callbacks_for(owner)?;
        Some(runtime.context(operations, self.reactor_usage_for(owner)))
    }
}

impl InstanceExecution {
    pub(super) fn open_callbacks(&self, dispatch: u64) -> Option<Arc<CompletionPort>> {
        let runtime = self.rt.as_ref()?;
        let instance = self.platform.instance;
        let operation_owner = if dispatch == INSTANCE_WORK {
            OperationOwner::Retained(instance)
        } else {
            OperationOwner::Dispatch { instance, dispatch }
        };
        runtime.issue(
            operation_owner,
            self.pending_futures_limit(dispatch),
            crate::execution_engine::operations::retained_entry_limit(
                self.platform.guest_resources.native_handles,
                self.platform.limits.pending_futures_per_dispatch,
                self.requests_per_instance,
            ),
            (dispatch == INSTANCE_WORK).then(|| Arc::downgrade(&self.background)),
        )
    }
}
