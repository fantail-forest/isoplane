use std::sync::Arc;

use isoplane_contracts::guest::result::ResultRecord;

use crate::bindings::{CellBindings, WakeSink};
use crate::futures::{FutureTable, WakeTarget};
#[cfg(any(test, feature = "test-util"))]
use crate::metrics::Metrics;
use crate::InstanceId;
use isoplane_sandbox::wasm_sandbox::network::OutboundConnections;

#[derive(Clone)]
pub(crate) struct Runtime {
    pub egress: Arc<OutboundConnections>,
    pub futures: Arc<FutureTable>,
    #[cfg(any(test, feature = "test-util"))]
    pub metrics: Arc<Metrics>,
    pub wake: Arc<dyn WakeSink>,
    pub reactor: tokio::runtime::Handle,
    pub usage: crate::reactor_accounting::TaskUsage,
}

impl Runtime {
    pub fn spawn(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.reactor.spawn(self.usage.clone().measure(future))
    }

    pub fn settle_future(&self, id: u64, result: ResultRecord) {
        if let WakeTarget::Instance(owner) = self.futures.complete(id, result) {
            self.wake.signal(owner);
        }
    }
}

pub(crate) trait Context {
    fn runtime(&self) -> Option<Runtime>;
    fn tenant(&self) -> &str;
    fn instance(&self) -> InstanceId;
    fn reach(&self) -> isoplane_sandbox::wasm_sandbox::network::Reach<'_>;
    fn connection_owner(
        &self,
    ) -> std::io::Result<isoplane_sandbox::wasm_sandbox::network::ConnectionOwner>;
    fn alloc(&self, import: &'static str) -> Option<u64>;
    /// A wake the host recreates in a later dispatch; see
    /// [`FutureTable::alloc_rearmable`].
    fn alloc_rearmable(&self, import: &'static str) -> Option<u64>;
}

impl Context for CellBindings {
    fn runtime(&self) -> Option<Runtime> {
        let owner = self.native_dispatch()?;
        self.rt().map(|runtime| Runtime {
            egress: runtime.services.egress.clone(),
            futures: runtime.futures.clone(),
            #[cfg(any(test, feature = "test-util"))]
            metrics: runtime.metrics.clone(),
            wake: runtime.wake.clone(),
            reactor: runtime.reactor.clone(),
            usage: self.ctx.reactor_usage_for(&owner),
        })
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
    fn alloc(&self, import: &'static str) -> Option<u64> {
        self.alloc(import, false)
    }
    fn alloc_rearmable(&self, import: &'static str) -> Option<u64> {
        self.alloc(import, true)
    }
}
