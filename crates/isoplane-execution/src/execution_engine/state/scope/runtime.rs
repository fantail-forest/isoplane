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

/// The resources for submitting operations and waking their owners on one host.
pub struct OperationRuntime {
    pub services: Arc<ExecutionServices>,
    pub futures: Arc<PendingOperations>,
    #[cfg(any(test, feature = "test-util"))]
    pub metrics: Arc<ExecutionMetrics>,
    pub wake: Arc<dyn ReadySignal>,
    /// Reactor threads own all I/O; an execution thread never awaits.
    pub reactor: tokio::runtime::Handle,
}

impl OperationRuntime {
    /// The one completion path, for the vtable's own futures and for
    /// `ExecutionEngine::complete_future`.
    pub fn settle_future(&self, id: u64, res: isoplane_contracts::guest::result::ResultRecord) {
        self.futures
            .publish(self.wake.as_ref(), id, self.futures.complete(id, res));
    }
}
