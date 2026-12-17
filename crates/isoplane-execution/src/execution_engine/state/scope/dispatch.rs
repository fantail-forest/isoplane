use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::cancellation::Cancellation;

pub struct InvocationState {
    id: u64,
    pub(crate) scope: isoplane_sandbox::wasm_sandbox::platform::DispatchScope,
    cancellation: Cancellation,
    /// The dispatch's implicit cancellation future; the host cancels by
    /// completing it, never by entering the instance.
    cancel_future: AtomicU64,
    pub(crate) reactor_attribution: crate::execution_engine::accounting::reactor::Attribution,
}

impl InvocationState {
    pub(super) fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            scope: isoplane_sandbox::wasm_sandbox::platform::DispatchScope::new(id),
            cancellation: Cancellation::default(),
            cancel_future: AtomicU64::new(0),
            reactor_attribution: crate::execution_engine::accounting::reactor::Attribution::default(
            ),
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn set_cancel_future(&self, id: u64) {
        self.cancel_future.store(id, Ordering::Relaxed);
    }

    pub(crate) fn cancel_future(&self) -> u64 {
        self.cancel_future.load(Ordering::Relaxed)
    }

    /// Requests cancellation; the guest sees it from the dispatch's next
    /// slice. Returns false if it was already requested.
    pub(crate) fn request_cancellation(&self) -> bool {
        self.cancellation.request()
    }

    pub(crate) fn cancellation_requested(&self) -> bool {
        self.cancellation.is_requested()
    }

    /// Once a slice has ended, the cancellation future to complete if the
    /// request has not yet reached the guest.
    pub(crate) fn take_undelivered_cancellation(&self) -> Option<u64> {
        (self.cancellation.take_undelivered() && self.cancel_future() != 0)
            .then(|| self.cancel_future())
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
