//! The scope supplied to native guest services for the active dispatch.
use super::{task::OperationScope, OperationCompletion};
use crate::wasm_sandbox::network::{
    ConnectionOwner, ConnectionSettings, NetworkLifetime, OutboundConnections, Reach,
};
use isoplane_contracts::identity::InstanceId;
use std::sync::Arc;

mod registration;
pub(in crate::wasm_sandbox) use registration::{Operation, ReactorWork};

/// A serving host binds its network once. All dispatches on that host
/// share connection accounting. Each receives its own completion sink and
/// reactor attribution through [OperationServices::dispatch].
pub struct OperationServices {
    connections: Arc<OutboundConnections>,
    #[cfg(feature = "rust-guests")]
    http: Arc<dyn super::HttpTransport>,
}

impl OperationServices {
    /// Select the standard transport with the default inline threshold.
    pub fn new(settings: ConnectionSettings) -> Self {
        #[cfg(feature = "rust-guests")]
        {
            Self::with_http(
                settings,
                Arc::new(crate::wasm_sandbox::PlainHttp::new(
                    isoplane_contracts::config::DEFAULT_INLINE_RESPONSE_BYTES,
                )),
            )
        }
        #[cfg(not(feature = "rust-guests"))]
        Self {
            connections: Arc::new(settings.bind()),
        }
    }

    /// Bind a host-selected transport before sharing the dispatch services.
    /// Destination authorization and instance accounting remain with the sandbox.
    #[cfg(feature = "rust-guests")]
    pub fn with_http(settings: ConnectionSettings, http: Arc<dyn super::HttpTransport>) -> Self {
        Self {
            connections: Arc::new(settings.bind()),
            http,
        }
    }

    pub fn instance_connections(&self, instance: InstanceId) -> u64 {
        self.connections.instance_connections(instance)
    }

    pub fn dispatch(
        &self,
        operations: Arc<dyn OperationCompletion>,
        reactor: tokio::runtime::Handle,
        usage: Arc<dyn OperationScope>,
        lifetime: NetworkLifetime,
    ) -> OperationContext {
        OperationContext::new(
            self.connections.clone(),
            operations,
            reactor,
            usage,
            lifetime,
            #[cfg(feature = "rust-guests")]
            Some(self.http.clone()),
        )
    }
}

#[cfg(feature = "test-util")]
impl OperationServices {
    #[cfg(feature = "rust-guests")]
    pub fn transport(&self) -> &dyn super::HttpTransport {
        self.http.as_ref()
    }

    pub async fn begin_connect(
        &self,
        owner: ConnectionOwner,
    ) -> Result<crate::wasm_sandbox::network::ConnectAttempt, crate::wasm_sandbox::NetworkError>
    {
        self.connections.begin_connect(owner).await
    }
}

/// Nonblocking host work stays on the reactor, with execution's attribution.
#[derive(Clone)]
pub struct OperationContext {
    operations: Arc<dyn OperationCompletion>,
    executor: OperationExecutor,
    connections: ConnectionContext,
    #[cfg(feature = "rust-guests")]
    http: Option<Arc<dyn super::HttpTransport>>,
}

#[derive(Clone)]
struct OperationExecutor {
    reactor: tokio::runtime::Handle,
    usage: Arc<dyn OperationScope>,
}

impl OperationExecutor {
    fn spawn(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.reactor.spawn(self.usage.measured(Box::pin(work)))
    }
}

/// A network wait retains its original lifetime and connection policy.
/// It has no way to register work, signal execution or spend another ticket.
#[derive(Clone)]
pub(in crate::wasm_sandbox) struct ConnectionContext {
    lifetime: NetworkLifetime,
    egress: Arc<OutboundConnections>,
    #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
    on_denial: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl OperationContext {
    pub(in crate::wasm_sandbox) fn for_preparation(
        policy: &super::PreparationNetwork,
        operations: Arc<dyn OperationCompletion>,
        usage: Arc<dyn OperationScope>,
        lifetime: NetworkLifetime,
    ) -> Result<Self, super::CaptureError> {
        Ok(Self::new(
            policy.connections()?,
            operations,
            tokio::runtime::Handle::current(),
            usage,
            lifetime,
            #[cfg(feature = "rust-guests")]
            None,
        ))
    }

    fn new(
        egress: Arc<OutboundConnections>,
        operations: Arc<dyn OperationCompletion>,
        reactor: tokio::runtime::Handle,
        usage: Arc<dyn OperationScope>,
        lifetime: NetworkLifetime,
        #[cfg(feature = "rust-guests")] http: Option<Arc<dyn super::HttpTransport>>,
    ) -> Self {
        Self {
            operations,
            executor: OperationExecutor { reactor, usage },
            connections: ConnectionContext {
                egress,
                lifetime,
                #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
                on_denial: None,
            },
            #[cfg(feature = "rust-guests")]
            http,
        }
    }

    pub(in crate::wasm_sandbox) fn signal(
        &self,
        signal: super::ControlSignal,
    ) -> super::SignalResult {
        self.operations.signal(signal)
    }

    pub(in crate::wasm_sandbox) fn discard_id(
        &self,
        id: super::OperationId,
    ) -> super::CompletionStatus {
        self.operations.discard_id(id)
    }

    pub(in crate::wasm_sandbox) fn reactor_now(&self) -> tokio::time::Instant {
        crate::wasm_sandbox::resources::reactor_now_on(&self.executor.reactor)
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn pending_deadlines(&self) -> usize {
        self.operations.pending_deadlines()
    }

    pub(in crate::wasm_sandbox) fn connections(&self) -> &ConnectionContext {
        &self.connections
    }

    #[cfg(feature = "test-util")]
    pub fn with_denial_observer(mut self, count: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.connections.on_denial = Some(count);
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
        self.executor.spawn(work)
    }
}

impl ConnectionContext {
    pub(in crate::wasm_sandbox) fn network(&self) -> &Arc<OutboundConnections> {
        &self.egress
    }

    pub(in crate::wasm_sandbox) fn lifetime(&self) -> &NetworkLifetime {
        &self.lifetime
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
