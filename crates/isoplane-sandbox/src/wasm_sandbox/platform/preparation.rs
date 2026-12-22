//! The preparation PAL owns the guest's native handles, platform clock
//! and network bindings. The execution host supplies a callback scoped to
//! this attempt and collects its reactor usage.
use super::NativeRequest;
use crate::wasm_sandbox::{
    api::{
        task::OperationScope, CaptureError, NativeIo, OperationContext, PreparationCompletion,
        PreparationConnections, PreparationId, PreparationNetwork,
    },
    network::{ConnectionOwner, ConnectionSettings, NetworkLifetime},
    resources::{GuestResourceTable, ResourceCount, ResourceLimits},
};
use isoplane_contracts::guest::native_io::{Error, PreparedResources, Response};
use std::sync::Arc;

pub struct PreparationOperations {
    id: PreparationId,
    owner: ConnectionOwner,
    resources: GuestResourceTable,
    runtime: OperationContext,
    completion: Arc<dyn PreparationCompletion>,
}

impl PreparationOperations {
    /// Bind once. Resuming a guest reuses the original handles, limits
    /// and completion receiver including its generation.
    pub fn open(
        id: PreparationId,
        policy: &PreparationNetwork,
        create: &PreparationConnections,
        lifetime: NetworkLifetime,
        completion: Arc<dyn PreparationCompletion>,
        usage: Arc<dyn OperationScope>,
    ) -> Result<Arc<Self>, CaptureError> {
        let owner = ConnectionOwner::new(policy.tenant.clone(), id.instance())
            .map_err(|error| CaptureError::State(error.into()))?
            .with_allowlist(policy.allowlist.clone());
        let connections = ConnectionSettings::for_preparation(policy, create, lifetime)?;
        let runtime = OperationContext::for_preparation(connections, completion.clone(), usage);
        let resources = GuestResourceTable::new(
            id.instance(),
            ResourceLimits {
                handles: ResourceCount(policy.native_handles),
            },
        );
        Ok(Arc::new(Self {
            id,
            owner,
            resources,
            runtime,
            completion,
        }))
    }

    pub(super) fn owner(&self) -> PreparationId {
        self.id
    }

    pub(super) fn begin_slice(&self) {
        self.resources.begin_slice(self.runtime.reactor_now());
    }

    pub(super) fn call(&self, request: NativeRequest) -> Result<Response, Error> {
        super::native::apply(
            &self.resources,
            request,
            NativeIo::bind(&self.owner, Some(&self.runtime)),
            || false, // Private initialization has no request cancellation.
        )
    }

    pub(super) fn finish(&self) -> Result<PreparedResources, Error> {
        let prepared = self.resources.prepared(self.runtime.reactor_now())?;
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
    pub fn native_io(&self, request: NativeRequest) -> Result<Response, Error> {
        self.call(request)
    }

    #[cfg(feature = "test-util")]
    pub fn callbacks(&self) -> Arc<dyn PreparationCompletion> {
        self.completion.clone()
    }

    #[cfg(feature = "test-util")]
    pub fn prepared(&self) -> Result<PreparedResources, Error> {
        self.finish()
    }
}
