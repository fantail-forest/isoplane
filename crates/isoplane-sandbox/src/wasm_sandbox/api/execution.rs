//! Callbacks required by the serving platform. They cannot re-enter Wasm.
use super::{OperationContext, OperationId};
use crate::wasm_sandbox::platform::{DispatchScope, InstancePlatform};
use std::sync::Arc;

/// One engine-owned invocation or retained work scope.
pub trait InvocationControl: Send + Sync + 'static {
    fn id(&self) -> u64;
    fn scope(&self) -> &DispatchScope;
    /// Only the frozen value observed at guest entry.
    fn cancelled(&self) -> bool;
}

/// Scheduling and cancellation stay with the execution owner. Calls made
/// by the platform use the original invocation's operation and usage scope.
pub trait ExecutionControl: Send + Sync + 'static {
    type Work: InvocationControl;
    fn platform(&self) -> &InstancePlatform;
    fn current(&self) -> Arc<Self::Work>;
    fn dispatch(&self, id: u64) -> Option<Arc<Self::Work>>;
    fn retained(&self) -> Arc<Self::Work>;
    fn context_for(&self, owner: &Self::Work) -> Option<OperationContext>;
    fn handoff_requested(&self) -> bool;
    fn request_turn(&self, id: u64) -> u64;
    fn discard(&self, id: OperationId);
    fn launch_refused(&self);
    fn entering(&self);
    fn grace(&self);
    fn returned(&self);
    /// Retire outstanding work when the store is revoked or never opened.
    fn release(&self);
    #[cfg(feature = "rust-guests")]
    fn fetcher(&self) -> Option<Arc<dyn crate::wasm_sandbox::outbound_http::Fetcher>> {
        None
    }
}
