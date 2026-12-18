use super::OperationRuntime;
use crate::execution_engine::{
    accounting::{
        reactor::{Attribution, Observer},
        ApplicationUsage,
    },
    callbacks::CompletionPort,
};
use isoplane_sandbox::wasm_sandbox::{
    ControlSignal, DispatchScope, InvocationControl, OperationCompletion, OperationContext,
};
use std::sync::Arc;

use super::cancellation::Cancellation;

pub struct InvocationState {
    pub(in crate::execution_engine) scope: DispatchScope,
    cancellation: Cancellation,
    /// The dispatch's implicit cancellation future; the host cancels by
    /// completing it, never by entering the instance.
    operations: Option<Arc<CompletionPort>>,
    reactor_attribution: Attribution,
}

impl InvocationState {
    pub(super) fn new(scope: DispatchScope, operations: Option<Arc<CompletionPort>>) -> Arc<Self> {
        Arc::new(Self {
            scope,
            cancellation: Cancellation::default(),
            operations,
            reactor_attribution: Attribution::default(),
        })
    }

    pub(in crate::execution_engine) fn id(&self) -> u64 {
        self.scope.dispatch()
    }

    pub(super) fn operations(&self) -> Option<Arc<CompletionPort>> {
        self.operations.clone()
    }

    pub(super) fn arm_cancellation(&self) -> u64 {
        self.operations
            .as_ref()
            .and_then(|port| port.cancellation_id())
            .map_or(0, |id| id.0)
    }

    /// Requests cancellation; the guest sees it from the dispatch's next
    /// slice. Returns false if it was already requested.
    pub(in crate::execution_engine) fn request_cancellation(&self) -> bool {
        self.cancellation.request()
    }

    pub(in crate::execution_engine) fn cancellation_requested(&self) -> bool {
        self.cancellation.is_requested()
    }

    /// Publish cancellation only after the running slice has released its
    /// observation of the previous value, or immediately while parked.
    pub(in crate::execution_engine) fn deliver_cancellation(&self) {
        if self.cancellation.take_undelivered() {
            if let Some(port) = &self.operations {
                port.signal(ControlSignal::Cancellation);
            }
        }
    }

    pub(super) fn begin_slice(&self) {
        self.cancellation.begin_slice();
    }

    pub(super) fn attribute_to(&self, observer: &Arc<dyn Observer>) {
        self.reactor_attribution.set(observer);
    }

    pub(super) fn context(
        &self,
        runtime: &OperationRuntime,
        port: Arc<CompletionPort>,
        meters: &Arc<ApplicationUsage>,
    ) -> OperationContext {
        let usage = crate::execution_engine::accounting::reactor::TaskUsage::new(
            meters.clone(),
            self.reactor_attribution.clone(),
        );
        runtime.context(port, usage, self.cancellation.network_lifetime())
    }

    /// Releases the incoming request body.
    pub(super) fn close(&self) {
        self.scope.close_upload();
    }
}

impl InvocationControl for InvocationState {
    fn id(&self) -> u64 {
        self.id()
    }
    fn scope(&self) -> &DispatchScope {
        &self.scope
    }
    fn cancelled(&self) -> bool {
        self.cancellation.observed()
    }
}

impl Drop for InvocationState {
    fn drop(&mut self) {
        self.close();
    }
}
