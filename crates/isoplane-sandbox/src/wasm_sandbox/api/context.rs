//! The scope supplied to native guest services for the active dispatch.
use super::{task::OperationScope, OperationCompletion};
use crate::wasm_sandbox::network::{
    ConnectionOwner, ConnectionSettings, NetworkLifetime, OutboundConnections, SharedConnections,
};
use isoplane_contracts::identity::InstanceId;
use std::sync::Arc;

mod registration;
#[cfg(feature = "rust-guests")]
pub(in crate::wasm_sandbox) use registration::Registration;
pub(in crate::wasm_sandbox) use registration::{Operation, ReactorWork};

/// A serving host binds its network once. All dispatches on that host
/// share connection accounting. Each receives its own completion sink and
/// reactor attribution through [OperationServices::dispatch].
pub struct OperationServices {
    connections: Arc<SharedConnections>,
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
            connections: settings.share(),
        }
    }

    /// Bind a host-selected transport before sharing the dispatch services.
    /// Destination authorization and instance accounting remain with the sandbox.
    #[cfg(feature = "rust-guests")]
    pub fn with_http(settings: ConnectionSettings, http: Arc<dyn super::HttpTransport>) -> Self {
        Self {
            connections: settings.share(),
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
        on_denial: Arc<dyn Fn() + Send + Sync>,
    ) -> OperationContext {
        OperationContext::new(
            self.connections.scope(lifetime, Some(on_denial)),
            operations,
            reactor,
            usage,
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
        self.connections
            .scope(Default::default(), None)
            .begin_connect(owner)
            .await
    }
}

/// Nonblocking host work stays on the reactor, with execution's attribution.
#[derive(Clone)]
pub struct OperationContext {
    operations: Arc<dyn OperationCompletion>,
    executor: OperationExecutor,
    connections: OutboundConnections,
    #[cfg(feature = "rust-guests")]
    http: Option<Arc<dyn super::HttpTransport>>,
}

#[derive(Clone)]
pub(in crate::wasm_sandbox) struct OperationExecutor {
    reactor: tokio::runtime::Handle,
    usage: Arc<dyn OperationScope>,
}

impl OperationExecutor {
    pub fn spawn(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::AbortHandle {
        self.reactor
            .spawn(self.usage.measured(Box::pin(work)))
            .abort_handle()
    }
}

impl OperationContext {
    pub(in crate::wasm_sandbox) fn for_preparation(
        connections: OutboundConnections,
        operations: Arc<dyn OperationCompletion>,
        usage: Arc<dyn OperationScope>,
    ) -> Self {
        Self::new(
            connections,
            operations,
            tokio::runtime::Handle::current(),
            usage,
            #[cfg(feature = "rust-guests")]
            None,
        )
    }

    fn new(
        connections: OutboundConnections,
        operations: Arc<dyn OperationCompletion>,
        reactor: tokio::runtime::Handle,
        usage: Arc<dyn OperationScope>,
        #[cfg(feature = "rust-guests")] http: Option<Arc<dyn super::HttpTransport>>,
    ) -> Self {
        Self {
            operations,
            executor: OperationExecutor { reactor, usage },
            connections,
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

    #[cfg(feature = "test-util")]
    pub fn callbacks(&self) -> Arc<dyn OperationCompletion> {
        self.operations.clone()
    }

    pub(in crate::wasm_sandbox) fn executor(&self) -> &OperationExecutor {
        &self.executor
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn pending_deadlines(&self) -> usize {
        self.operations.pending_deadlines()
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn http(&self) -> Option<Arc<dyn super::HttpTransport>> {
        self.http.clone()
    }

    pub(in crate::wasm_sandbox) fn connections(&self) -> &OutboundConnections {
        &self.connections
    }
}

/// Borrow the dispatch chosen at PAL entry for one nonblocking call.
/// Only a registered job can carry work beyond the end of this borrow.
#[derive(Clone, Copy)]
pub(in crate::wasm_sandbox) struct NativeIo<'a> {
    pub connection: &'a ConnectionOwner,
    pub reactor: Option<NativeReactor<'a>>,
}

impl<'a> NativeIo<'a> {
    pub fn bind(owner: &'a ConnectionOwner, dispatch: Option<&'a OperationContext>) -> Self {
        Self {
            connection: owner,
            reactor: dispatch.map(NativeReactor),
        }
    }
}

/// A native job may register and await timers or socket readiness. It has
/// no authority to signal the guest or discard another operation.
#[derive(Clone, Copy)]
pub(in crate::wasm_sandbox) struct NativeReactor<'a>(&'a OperationContext);

impl NativeReactor<'_> {
    pub fn now(&self) -> tokio::time::Instant {
        self.0.reactor_now()
    }

    #[cfg(feature = "rust-guests")]
    pub fn pending_deadlines(&self) -> usize {
        self.0.pending_deadlines()
    }

    pub fn connections(&self) -> &OutboundConnections {
        self.0.connections()
    }
}
