//! The preparation PAL owns the guest's native handles, platform clock
//! and network bindings. The execution host supplies a callback scoped to
//! this attempt and collects its reactor usage.
use super::NativeResources;
use crate::wasm_sandbox::{
    api::{
        task::OperationScope, CaptureError, OperationContext, PreparationCompletion, PreparationId,
        PreparationNetwork, ResourceOwner,
    },
    network::{ConnectionOwner, NetworkLifetime, Reach},
    resources::{reactor_now_on, ResourceCount, ResourceLimits},
};
use isoplane_contracts::{
    guest::native_io::{Error, PreparedResources, Request, Response},
    identity::InstanceId,
};
use std::sync::Arc;

pub struct PreparationOperations {
    id: PreparationId,
    owner: ConnectionOwner,
    allowlist: Option<Vec<String>>,
    resources: NativeResources,
    runtime: OperationContext,
    completion: Arc<dyn PreparationCompletion>,
}

impl PreparationOperations {
    /// Bind once. Resuming a guest reuses the original handles, limits
    /// and completion receiver including its generation.
    pub fn open(
        id: PreparationId,
        policy: &PreparationNetwork,
        lifetime: NetworkLifetime,
        completion: Arc<dyn PreparationCompletion>,
        usage: Arc<dyn OperationScope>,
    ) -> Result<Arc<Self>, CaptureError> {
        let owner = ConnectionOwner::new(policy.tenant.clone(), id.instance())
            .map_err(|error| CaptureError::State(error.into()))?;
        let runtime = OperationContext::new(
            policy.connections()?,
            completion.clone(),
            tokio::runtime::Handle::current(),
            usage,
        )
        .with_network_lifetime(lifetime);
        let resources = NativeResources::new(
            id.instance(),
            ResourceLimits {
                handles: ResourceCount(policy.native_handles),
            },
        );
        Ok(Arc::new(Self {
            id,
            owner,
            allowlist: policy.allowlist.clone(),
            resources,
            runtime,
            completion,
        }))
    }

    pub(super) fn owner(&self) -> PreparationId {
        self.id
    }

    pub(super) fn begin_slice(&self) {
        self.resources
            .begin_slice(reactor_now_on(&self.runtime.reactor));
    }

    pub(super) fn call(&self, request: Request) -> Result<Response, Error> {
        self.resources.apply(request, self)
    }

    pub(super) fn finish(&self) -> Result<PreparedResources, Error> {
        let prepared = self
            .resources
            .prepared(reactor_now_on(&self.runtime.reactor))?;
        if !self.completion.can_capture(self.id) {
            return Err(Error::InvalidState(
                "initialization has undelivered native completions",
            ));
        }
        Ok(prepared)
    }

    /// May run before the final worker returns. Revocation also prevents a
    /// retained copy of the preparation inputs from opening new handles.
    pub fn revoke(&self) {
        self.resources.revoke();
    }

    #[cfg(feature = "test-util")]
    pub fn native_io(&self, request: Request) -> Result<Response, Error> {
        self.call(request)
    }

    #[cfg(feature = "test-util")]
    pub fn prepared(&self) -> Result<PreparedResources, Error> {
        self.finish()
    }
}

impl ResourceOwner for PreparationOperations {
    fn runtime(&self) -> Option<OperationContext> {
        Some(self.runtime.clone())
    }
    fn tenant(&self) -> &str {
        self.owner.tenant()
    }
    fn instance(&self) -> InstanceId {
        self.id.instance()
    }
    fn reach(&self) -> Reach<'_> {
        Reach {
            allowlist: self.allowlist.as_deref(),
            exceptions: self.owner.exceptions(),
        }
    }
    fn connection_owner(&self) -> std::io::Result<ConnectionOwner> {
        Ok(self.owner.clone())
    }
}
