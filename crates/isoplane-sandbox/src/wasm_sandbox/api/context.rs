//! The scope supplied to native guest services for the active dispatch.
use super::{task::OperationScope, OperationCompletion};
use crate::wasm_sandbox::network::{ConnectionOwner, NetworkLifetime, OutboundConnections, Reach};
use isoplane_contracts::identity::InstanceId;
use std::sync::Arc;

/// Nonblocking host work stays on the reactor, with execution's attribution.
#[derive(Clone)]
pub struct OperationContext {
    pub(in crate::wasm_sandbox) lifetime: NetworkLifetime,
    pub(in crate::wasm_sandbox) egress: Arc<OutboundConnections>,
    pub(in crate::wasm_sandbox) operations: Arc<dyn OperationCompletion>,
    pub(in crate::wasm_sandbox) reactor: tokio::runtime::Handle,
    usage: Arc<dyn OperationScope>,
    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) http: Option<Arc<dyn super::HttpTransport>>,
    #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
    on_denial: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl OperationContext {
    pub fn new(
        egress: Arc<OutboundConnections>,
        operations: Arc<dyn OperationCompletion>,
        reactor: tokio::runtime::Handle,
        usage: Arc<dyn OperationScope>,
    ) -> Self {
        Self {
            lifetime: NetworkLifetime::default(),
            egress,
            operations,
            reactor,
            usage,
            #[cfg(feature = "rust-guests")]
            http: None,
            #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
            on_denial: None,
        }
    }

    pub fn with_network_lifetime(mut self, lifetime: NetworkLifetime) -> Self {
        self.lifetime = lifetime;
        self
    }

    /// Serving contexts alone receive the Rust guest HTTP transport.
    #[cfg(feature = "rust-guests")]
    pub fn with_http(mut self, transport: Arc<dyn super::HttpTransport>) -> Self {
        self.http = Some(transport);
        self
    }

    #[cfg(feature = "test-util")]
    pub fn with_denial_observer(mut self, count: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_denial = Some(count);
        self
    }

    #[cfg(feature = "test-util")]
    pub fn callbacks(&self) -> Arc<dyn OperationCompletion> {
        self.operations.clone()
    }

    pub(in crate::wasm_sandbox) fn spawn(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.reactor.spawn(self.usage.measured(Box::pin(work)))
    }

    #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
    pub(in crate::wasm_sandbox) fn record_denial(&self) {
        if let Some(count) = &self.on_denial {
            count();
        }
    }
}

pub trait ResourceOwner {
    fn runtime(&self) -> Option<OperationContext>;
    fn tenant(&self) -> &str;
    fn instance(&self) -> InstanceId;
    fn reach(&self) -> Reach<'_>;
    fn connection_owner(&self) -> std::io::Result<ConnectionOwner>;
}
