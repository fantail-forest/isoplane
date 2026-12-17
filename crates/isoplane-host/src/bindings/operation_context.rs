use super::CellBindings;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::api::{OperationContext, OperationOwner, ResourceOwner};
use std::sync::Arc;

impl CellBindings {
    pub(super) fn context_for(
        &self,
        owner: &super::dispatch::DispatchState,
    ) -> Option<OperationContext> {
        let runtime = self.rt()?;
        let instance = self.ctx.instance;
        let dispatch = owner.id();
        let operation_owner = if dispatch == crate::futures::INSTANCE_WORK {
            OperationOwner::Retained(instance)
        } else {
            OperationOwner::Dispatch { instance, dispatch }
        };
        runtime.futures.set_entry_limit(
            instance,
            crate::futures::retained_entry_limit(
                self.ctx.guest_resources.native_handles,
                self.ctx.limits.pending_futures_per_dispatch,
                self.ctx.requests_per_instance,
            ),
        );
        let operations = runtime.futures.bind(
            operation_owner,
            self.ctx.pending_futures_limit(dispatch),
            runtime.wake.clone(),
        )?;
        #[cfg(any(test, feature = "test-util"))]
        let metrics = runtime.metrics.clone();
        Some(OperationContext {
            egress: runtime.services.egress.clone(),
            operations,
            reactor: runtime.reactor.clone(),
            usage: Arc::new(self.ctx.reactor_usage_for(owner)),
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
impl ResourceOwner for CellBindings {
    fn runtime(&self) -> Option<OperationContext> {
        self.context_for(&*self.native_dispatch()?)
    }
    fn tenant(&self) -> &str {
        &self.ctx.tenant
    }
    fn instance(&self) -> InstanceId {
        self.ctx.instance
    }
    fn reach(&self) -> isoplane_sandbox::wasm_sandbox::network::Reach<'_> {
        isoplane_sandbox::wasm_sandbox::network::Reach {
            allowlist: self.ctx.allowlist.as_deref(),
            exceptions: &self.ctx.endpoint_exceptions,
        }
    }
    fn connection_owner(
        &self,
    ) -> std::io::Result<isoplane_sandbox::wasm_sandbox::network::ConnectionOwner> {
        Ok(
            isoplane_sandbox::wasm_sandbox::network::ConnectionOwner::new(
                self.ctx.tenant.clone(),
                self.ctx.instance,
            )?
            .with_application_limits(&self.ctx.limits)
            .with_exceptions(self.ctx.endpoint_exceptions.clone()),
        )
    }
}
