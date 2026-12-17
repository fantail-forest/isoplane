//! The scope supplied to native guest services for the active dispatch.
use super::{task::OperationScope, OperationCompletion};
use crate::wasm_sandbox::network::{ConnectionOwner, OutboundConnections, Reach};
use isoplane_contracts::identity::InstanceId;
use std::sync::Arc;

/// Nonblocking host work stays on the reactor, with execution's attribution.
#[derive(Clone)]
pub struct OperationContext {
    pub egress: Arc<OutboundConnections>,
    pub operations: Arc<dyn OperationCompletion>,
    pub reactor: tokio::runtime::Handle,
    pub usage: Arc<dyn OperationScope>,
    pub on_denial: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl OperationContext {
    pub fn spawn(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.reactor.spawn(self.usage.measured(Box::pin(work)))
    }

    pub fn record_denial(&self) {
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
