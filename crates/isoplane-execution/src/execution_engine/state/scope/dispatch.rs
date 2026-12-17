use crate::execution_engine::callbacks::CompletionPort;
use isoplane_sandbox::wasm_sandbox::api::{ControlSignal, OperationCompletion};
use std::sync::Arc;

use super::cancellation::Cancellation;

pub struct InvocationState {
    id: u64,
    pub(crate) scope: isoplane_sandbox::wasm_sandbox::platform::DispatchScope,
    cancellation: Cancellation,
    /// The dispatch's implicit cancellation future; the host cancels by
    /// completing it, never by entering the instance.
    operations: Option<Arc<CompletionPort>>,
    pub(crate) reactor_attribution: crate::execution_engine::accounting::reactor::Attribution,
}

impl InvocationState {
    pub(super) fn new(id: u64, operations: Option<Arc<CompletionPort>>) -> Arc<Self> {
        Arc::new(Self {
            id,
            scope: isoplane_sandbox::wasm_sandbox::platform::DispatchScope::new(id),
            cancellation: Cancellation::default(),
            operations,
            reactor_attribution: crate::execution_engine::accounting::reactor::Attribution::default(
            ),
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn operations(&self) -> Option<Arc<CompletionPort>> {
        self.operations.clone()
    }

    pub(crate) fn arm_cancellation(&self) -> u64 {
        self.operations
            .as_ref()
            .and_then(|port| port.cancellation_id())
            .map_or(0, |id| id.0)
    }

    /// Requests cancellation; the guest sees it from the dispatch's next
    /// slice. Returns false if it was already requested.
    pub(crate) fn request_cancellation(&self) -> bool {
        self.cancellation.request()
    }

    pub(crate) fn cancellation_requested(&self) -> bool {
        self.cancellation.is_requested()
    }

    /// Publish cancellation only after the running slice has released its
    /// observation of the previous value, or immediately while parked.
    pub(crate) fn deliver_cancellation(&self) {
        if self.cancellation.take_undelivered() {
            if let Some(port) = &self.operations {
                port.signal(ControlSignal::Cancellation);
            }
        }
    }

    pub(super) fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// Releases the incoming request body.
    pub(super) fn close(&self) {
        self.scope.streams.close_upload();
    }
}

impl Drop for InvocationState {
    fn drop(&mut self) {
        self.close();
    }
}
