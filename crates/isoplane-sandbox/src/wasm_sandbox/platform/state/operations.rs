//! Bind an operation to the owning dispatch and its instance resources.
//! No import adapter can hold the table or start work before registration.
use super::{DispatchScope, InstancePlatform};
use crate::wasm_sandbox::{
    api::{
        ControlSignal, NativeIo, Operation, OperationContext, OperationError, OperationKind,
        SignalResult,
    },
    platform::{native, BindingError, NativeRequest},
    streams::{RequestStreams, ResponseHandle},
};
#[cfg(feature = "rust-guests")]
use crate::wasm_sandbox::{outbound_http::OutboundHttp, resources::BodyHandle};
use isoplane_contracts::{
    guest::native_io::{Error, PreparedResources, Response},
    identity::{DispatchId, OperationId},
    streams::StreamError,
};
use std::sync::Arc;

impl InstancePlatform {
    fn work_cancelled(&self, owner: &DispatchScope) -> bool {
        owner.cancelled() || self.current().cancelled()
    }

    pub(in crate::wasm_sandbox::platform) fn request_turn(
        &self,
        dispatch: DispatchId,
    ) -> Option<OperationId> {
        let (target, signal) = match dispatch {
            DispatchId::NONE => return None,
            DispatchId::BACKGROUND => (self.retained.clone(), ControlSignal::Background),
            id => (self.dispatch(id)?, ControlSignal::Continuation),
        };
        let ctx = self.context_for(&target)?;
        match ctx.signal(signal) {
            SignalResult::ControlId(id) => Some(id),
            SignalResult::BackgroundRequested | SignalResult::Inactive => None,
        }
    }

    /// Launch refusal gives the caller zero and produces no completion.
    fn launch(
        &self,
        owner: Arc<DispatchScope>,
        kind: OperationKind,
        start: impl FnOnce(Operation<'_>, &DispatchScope, &OperationContext),
    ) -> Option<OperationId> {
        let context = self.context_for(&owner)?;
        let Ok(operation) = Operation::begin(context, kind) else {
            #[cfg(feature = "test-util")]
            if let Some(observe) = &self.refusal {
                observe();
            }
            tracing::warn!(
                tenant = %self.tenant(), instance = %self.instance(),
                dispatch = owner.id().number(), import = kind.import().name(),
                "pending-futures cap refused an operation"
            );
            return None;
        };
        let id = operation.id();
        if self.work_cancelled(&owner) {
            operation.settle(Err(OperationError::Cancelled));
        } else {
            start(operation, &owner, context);
        }
        Some(id)
    }

    pub(in crate::wasm_sandbox::platform) fn cancel_operation(&self, id: OperationId) {
        if let Some(current) = self.context_for(&self.current()) {
            current.discard_id(id);
        }
    }

    pub(in crate::wasm_sandbox::platform) fn can_have_body(&self, id: DispatchId) -> Option<bool> {
        self.dispatch(id)?.exchange().can_have_body().ok()
    }

    pub(in crate::wasm_sandbox::platform) fn start_response(
        &self,
        id: DispatchId,
        payload: &[u8],
    ) -> Result<ResponseHandle, StreamError> {
        let owner = self.dispatch(id).ok_or(StreamError::Cancelled)?;
        self.streams.start(
            owner.exchange(),
            owner.cancelled(),
            payload,
            self.context_for(&owner).map(OperationContext::executor),
        )
    }

    pub(in crate::wasm_sandbox::platform) fn read_request(
        &self,
        dispatch: DispatchId,
        requested: i32,
    ) -> Option<OperationId> {
        self.launch(
            self.dispatch(dispatch)?,
            OperationKind::UploadRead,
            |operation, owner, _| {
                RequestStreams::begin_read(owner.exchange(), operation, requested)
            },
        )
    }

    pub(in crate::wasm_sandbox::platform) fn write_response(
        &self,
        handle: ResponseHandle,
        bytes: &[u8],
    ) -> Option<OperationId> {
        let owner = self.dispatch(self.streams.owner(&handle)?)?;
        self.launch(
            owner,
            OperationKind::ResponseWrite,
            |operation, owner, _| {
                self.streams
                    .write(owner.exchange(), operation, &handle, bytes)
            },
        )
    }

    fn native_dispatch(&self, selected: DispatchId) -> Option<Arc<DispatchScope>> {
        match selected {
            DispatchId::NONE => Some(self.current()),
            DispatchId::BACKGROUND => Some(self.retained.clone()),
            id => self.dispatch(id),
        }
    }

    pub(in crate::wasm_sandbox::platform) fn restore_resources(
        &self,
        selected: DispatchId,
        prepared: &PreparedResources,
    ) -> Result<(), BindingError> {
        let now = self
            .native_dispatch(selected)
            .as_deref()
            .and_then(|owner| self.context_for(owner))
            .map_or_else(tokio::time::Instant::now, OperationContext::reactor_now);
        self.resources.restore_prepared(prepared, now).map_err(|error| {
            tracing::warn!(tenant = %self.tenant(), instance = %self.instance(), %error, "prepared native resources refused");
            BindingError::InvalidRequest("invalid prepared native resources")
        })
    }

    pub(in crate::wasm_sandbox::platform) fn apply_native(
        &self,
        selected: DispatchId,
        request: NativeRequest,
    ) -> Result<Response, Error> {
        let owner = self
            .native_dispatch(selected)
            .ok_or_else(|| Error::Denied("native I/O dispatch has ended".into()))?;
        native::apply(
            &self.resources,
            request,
            NativeIo::bind(&self.network, self.context_for(&owner)),
            || self.work_cancelled(&owner),
        )
    }

    #[cfg(feature = "test-util")]
    pub(in crate::wasm_sandbox::platform) fn with_native_fixture<T>(
        &self,
        selected: DispatchId,
        call: impl FnOnce(NativeIo<'_>) -> T,
    ) -> T {
        let owner = self.native_dispatch(selected);
        let context = owner.as_deref().and_then(|scope| self.context_for(scope));
        call(NativeIo::bind(&self.network, context))
    }
}

#[cfg(feature = "rust-guests")]
impl InstancePlatform {
    pub(in crate::wasm_sandbox::platform) fn deadline(
        &self,
        delay: std::time::Duration,
    ) -> Option<OperationId> {
        self.launch(
            self.current(),
            OperationKind::Deadline,
            |operation, _, _| self.resources.arm_deadline(operation, delay),
        )
    }

    fn outbound<'a>(&'a self, context: &'a OperationContext) -> OutboundHttp<'a> {
        OutboundHttp::new(&self.network, &self.resources, context.connections())
    }

    /// Decode only for an accepted, uncancelled ticket.
    pub(in crate::wasm_sandbox::platform) fn fetch(
        &self,
        decode: impl FnOnce() -> Option<isoplane_contracts::guest::calls::FetchRequest>,
    ) -> Option<OperationId> {
        self.launch(
            self.current(),
            OperationKind::Fetch,
            |operation, _, context| {
                let Some(request) = decode() else {
                    return operation.settle(Err(OperationError::Denied(
                        "malformed fetch request".into(),
                    )));
                };
                let Some(transport) = context.http() else {
                    return operation.settle(Err(OperationError::Cancelled));
                };
                self.outbound(context)
                    .fetch(operation, transport, request, self.buffers.share())
            },
        )
    }

    pub(in crate::wasm_sandbox::platform) fn read_body(
        &self,
        handle: BodyHandle,
        limit: u32,
    ) -> Option<OperationId> {
        self.launch(
            self.current(),
            OperationKind::BodyRead,
            |operation, _, context| self.outbound(context).read(operation, handle, limit),
        )
    }
}
