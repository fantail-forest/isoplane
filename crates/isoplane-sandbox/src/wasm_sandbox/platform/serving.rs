use super::NativeRequest;
use super::NativeRequest::{Handle, Socket};
use super::{DispatchScope, InstancePlatform};
use crate::wasm_sandbox::{network::SocketOperation, resources::HandleRequest};
use std::sync::Arc;

#[cfg(feature = "rust-guests")]
use crate::wasm_sandbox::{
    api::OperationValue, outbound_http::OutboundHttp, resources::BodyHandle,
};
use crate::wasm_sandbox::{GuestImport, PlatformServices, RequestStreams, ResponseHandle};
use isoplane_contracts::guest::imports::{self, HostImport, ImportKind};
use isoplane_contracts::guest::status::TrapCode;

use crate::wasm_sandbox::api::{
    ControlSignal, Operation, OperationError, OperationKind, SignalResult,
};
use crate::wasm_sandbox::api::{NativeIo, OperationContext};
use isoplane_contracts::identity::{DispatchId, OperationId};

/// One per instance, moved into the engine at activation.
pub struct ServingPlatform {
    pub(super) platform: Arc<InstancePlatform>,
    native_owner: DispatchId,
}

impl ServingPlatform {
    pub fn new(platform: Arc<InstancePlatform>) -> Self {
        Self {
            platform,
            native_owner: DispatchId::NONE,
        }
    }
    pub fn boxed(platform: Arc<InstancePlatform>) -> Box<dyn PlatformServices> {
        Box::new(Self::new(platform))
    }

    fn work_cancelled(&self, owner: &DispatchScope) -> bool {
        owner.cancelled() || self.platform.current().cancelled()
    }

    fn native_dispatch(&self) -> Option<Arc<DispatchScope>> {
        match self.native_owner {
            DispatchId::NONE => Some(self.platform.current()),
            DispatchId::BACKGROUND => Some(self.platform.retained()),
            owner => self.platform.dispatch(owner),
        }
    }

    #[cfg(feature = "rust-guests")]
    fn outbound<'a>(&'a self, context: &'a OperationContext) -> OutboundHttp<'a> {
        OutboundHttp::new(
            self.platform.connection_owner(),
            &self.platform.resources,
            context.connections(),
        )
    }

    fn request_turn(&self, dispatch: DispatchId) -> Option<OperationId> {
        let (target, signal) = match dispatch {
            DispatchId::NONE => return None,
            DispatchId::BACKGROUND => (self.platform.retained(), ControlSignal::Background),
            id => (self.platform.dispatch(id)?, ControlSignal::Continuation),
        };
        let ctx = self.platform.context_for(&target)?;
        match ctx.signal(signal) {
            SignalResult::ControlId(id) => Some(id),
            SignalResult::BackgroundRequested | SignalResult::Inactive => None,
        }
    }

    /// Launch refusal gives the caller zero and produces no completion.
    fn launch(
        &self,
        owner: Option<Arc<DispatchScope>>,
        kind: OperationKind,
        start: impl FnOnce(Operation<'_>, &DispatchScope, &OperationContext),
    ) -> Option<OperationId> {
        let owner = owner?;
        let context = self.platform.context_for(&owner)?;
        let Ok(operation) = Operation::begin(context, kind) else {
            #[cfg(feature = "test-util")]
            self.platform.launch_refused();
            tracing::warn!(
                tenant = %self.platform.tenant(), instance = %self.platform.instance(),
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

    #[cfg(feature = "rust-guests")]
    pub(super) fn decode<T: serde::de::DeserializeOwned>(&self, payload: &[u8]) -> Option<T> {
        match postcard::from_bytes(payload) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(tenant = %self.platform.tenant(), error = %e, "malformed import payload");
                self.platform.latch_trap(TrapCode::Protocol);
                None
            }
        }
    }
}

impl PlatformServices for ServingPlatform {
    fn restore_prepared_resources(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), crate::wasm_sandbox::api::BindingError> {
        let now = self
            .native_dispatch()
            .as_deref()
            .and_then(|owner| self.platform.context_for(owner))
            .map_or_else(tokio::time::Instant::now, OperationContext::reactor_now);
        self.platform.resources.restore_prepared(prepared, now).map_err(|error| {
            tracing::warn!(tenant = %self.platform.tenant(), instance = %self.platform.instance(), %error, "prepared native resources refused");
            crate::wasm_sandbox::api::BindingError::InvalidRequest("invalid prepared native resources")
        })
    }

    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(self.platform.limits().instance_memory_max)
    }

    fn native_io(
        &mut self,
        request: NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        let starts_work = match &request {
            Handle(HandleRequest::Timer(duration)) => duration.0 != 0,
            Handle(HandleRequest::Network | HandleRequest::Subscribe(_)) => true,
            Handle(
                HandleRequest::Ready(_)
                | HandleRequest::ErrorMessage(_)
                | HandleRequest::ErrorCode(_)
                | HandleRequest::Poll(_)
                | HandleRequest::Drop { .. },
            ) => false,
            Socket(
                SocketOperation::SocketAddress { .. }
                | SocketOperation::NoDelay { .. }
                | SocketOperation::KeepAlive { .. }
                | SocketOperation::BufferSize { .. }
                | SocketOperation::Shutdown { .. },
            ) => false,
            Socket(
                SocketOperation::Resolve { .. }
                | SocketOperation::NextAddress(_)
                | SocketOperation::CreateTcp(_)
                | SocketOperation::Connect { .. }
                | SocketOperation::FinishConnect(_)
                | SocketOperation::Read { .. }
                | SocketOperation::TrySend { .. },
            ) => true,
        };
        let owner = self.native_dispatch().ok_or_else(|| {
            isoplane_contracts::guest::native_io::Error::Denied(
                "native I/O dispatch has ended".into(),
            )
        })?;
        if starts_work && self.work_cancelled(&owner) {
            return Err(isoplane_contracts::guest::native_io::Error::Denied(
                "dispatch is cancelled".into(),
            ));
        }
        let context = self.platform.context_for(&owner);
        super::native::apply(
            &self.platform.resources,
            request,
            NativeIo::bind(self.platform.connection_owner(), context),
        )
    }

    fn call_future(&mut self, call: GuestImport<'_>) -> Option<OperationId> {
        match call.import {
            HostImport::DispatchReady => {
                self.request_turn(DispatchId::from_number(call.scalars[0]))
            }
            HostImport::ReqBodyRead => self.launch(
                self.platform
                    .dispatch(DispatchId::from_number(call.scalars[1])),
                OperationKind::UploadRead,
                |operation, owner, _| {
                    RequestStreams::begin_read(owner.exchange(), operation, call.scalars[0] as i32)
                },
            ),
            HostImport::RespWrite => {
                let handle = ResponseHandle::from_guest(call.scalars[0] as u32)?;
                let streams = self.platform.streams();
                let owner = streams
                    .owner(&handle)
                    .and_then(|id| self.platform.dispatch(id));
                self.launch(
                    owner,
                    OperationKind::ResponseWrite,
                    |operation, owner, _| {
                        streams.write(owner.exchange(), operation, &handle, call.payload)
                    },
                )
            }
            #[cfg(feature = "rust-guests")]
            HostImport::ClockDeadlineIn => self.launch(
                Some(self.platform.current()),
                OperationKind::Deadline,
                |operation, _, context| {
                    let now = match self
                        .platform
                        .resources
                        .timer_start(context.pending_deadlines())
                    {
                        Ok(start) => start,
                        Err(error) => return operation.settle(Err(error)),
                    };
                    let Some(deadline) =
                        now.checked_add(std::time::Duration::from_millis(call.scalars[0]))
                    else {
                        return operation
                            .settle(Err(OperationError::Denied("invalid deadline".into())));
                    };
                    operation.spawn(move |completion| async move {
                        tokio::time::sleep_until(deadline).await;
                        completion.settle(Ok(OperationValue::default()));
                    });
                },
            ),
            #[cfg(feature = "rust-guests")]
            HostImport::HttpFetch => self.launch(
                Some(self.platform.current()),
                OperationKind::Fetch,
                |operation, _, context| {
                    let Some(req) =
                        self.decode::<isoplane_contracts::guest::calls::FetchRequest>(call.payload)
                    else {
                        return operation.settle(Err(OperationError::Denied(
                            "malformed fetch request".into(),
                        )));
                    };
                    let Some(transport) = context.http() else {
                        return operation.settle(Err(OperationError::Cancelled));
                    };
                    self.outbound(context).fetch(
                        operation,
                        transport,
                        req,
                        self.platform.outbound_buffers(),
                    )
                },
            ),
            #[cfg(feature = "rust-guests")]
            HostImport::HttpBodyRead => self.launch(
                Some(self.platform.current()),
                OperationKind::BodyRead,
                |operation, _, context| {
                    self.outbound(context).read(
                        operation,
                        BodyHandle(call.scalars[0] as u32),
                        call.scalars[1] as u32,
                    )
                },
            ),
            _ => {
                self.platform.latch_trap(TrapCode::Protocol);
                None
            }
        }
    }

    fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        let def = call.import.definition();
        if matches!(def.kind, ImportKind::Future) {
            self.platform.latch_trap(TrapCode::Protocol);
            return 0;
        }
        let ctx = &self.platform;

        match call.import {
            HostImport::Abort => {
                let msg = String::from_utf8_lossy(call.payload).to_string();
                tracing::warn!(tenant = %ctx.tenant(), instance = %ctx.instance(), %msg, "guest abort");
                ctx.latch_trap(TrapCode::Panic);
                0
            }
            HostImport::LogEmit => self.log_emit(call.payload, call.scalars),
            #[cfg(feature = "rust-guests")]
            HostImport::TraceSpanBegin => self.trace_span_begin(call.payload),
            #[cfg(feature = "rust-guests")]
            HostImport::TraceSpanEnd => self.trace_span_end(call.scalars[0] as i32),

            HostImport::WorkerHandoff => i64::from(self.platform.handoff_requested()),
            HostImport::NativeIoDispatch => {
                self.native_owner = DispatchId::from_number(call.scalars[0]);
                0
            }
            HostImport::ClockNowCoarse => ctx.slice_clock_ms() as i64,

            HostImport::FutureCancel => {
                if let Some(ctx) = self.platform.context_for(&self.platform.current()) {
                    ctx.discard_id(call.scalars[0].into());
                }
                0
            }
            HostImport::ReqBodyCanHaveBody => {
                self.req_body_can_have_body(DispatchId::from_number(call.scalars[0]))
            }
            HostImport::RespNew => {
                self.resp_new(call.payload, DispatchId::from_number(call.scalars[0]))
            }
            HostImport::RespFinish => self.resp_finish(call.scalars[0] as u32),

            other => {
                tracing::error!(import = other.name(), "sync import with no route");
                ctx.latch_trap(TrapCode::CapabilityViolation);
                0
            }
        }
    }

    /// The host writes into a host-side buffer and the engine copies it in, so
    /// no host pointer enters guest memory.
    fn call_fill(
        &mut self,
        call: GuestImport<'_>,
        out: &mut [u8],
    ) -> Result<i64, crate::wasm_sandbox::api::BindingError> {
        use crate::wasm_sandbox::api::BindingError;
        match call.import {
            HostImport::EntropyFill => {
                if out.len() > imports::MAX_OUT_BUFFER_BYTES {
                    return Err(BindingError::InvalidRequest(
                        "entropy draw exceeds the output-buffer cap",
                    ));
                }
                crate::wasm_sandbox::platform::entropy::fill(out)
                    .map_err(|error| BindingError::Entropy(std::io::Error::other(error)))?;

                Ok(out.len() as i64)
            }
            HostImport::RuntimeConfigGet => Ok(self.platform.runtime_config_get(out)),
            other => {
                tracing::error!(import = other.name(), "fill import with no route");
                self.platform.latch_trap(TrapCode::Protocol);
                Err(BindingError::Unsupported(other.name()))
            }
        }
    }

    /// Snapshots native timer time and cancellation as the engine enters the guest.
    fn begin_slice(&mut self) {
        self.native_owner = DispatchId::NONE;
        self.platform.begin_slice();
    }
    fn enter_grace(&mut self) {
        let scope = self.platform.current();
        if scope.id() != DispatchId::BACKGROUND && scope.request_cancellation() {
            tracing::debug!(
                tenant = %self.platform.tenant(), instance = %self.platform.instance(),
                dispatch = scope.id().number(),
                "dispatch entered its grace window: cancellation requested"
            );
        }
    }
    fn end_slice(&mut self) {
        self.platform.current().deliver_cancellation();
    }
    fn slice_clock_ms(&self) -> u64 {
        self.platform.slice_clock_ms()
    }
}

#[cfg(feature = "test-util")]
impl ServingPlatform {
    pub fn instance(&self) -> isoplane_contracts::identity::InstanceId {
        self.platform.instance()
    }
    pub(super) fn test_native_io<T>(&self, call: impl FnOnce(NativeIo<'_>) -> T) -> T {
        let owner = self.native_dispatch();
        let context = owner
            .as_deref()
            .and_then(|scope| self.platform.context_for(scope));
        call(NativeIo::bind(self.platform.connection_owner(), context))
    }
}

impl ServingPlatform {
    pub(super) fn req_body_can_have_body(&self, owner: DispatchId) -> i64 {
        if let Some(present) = self
            .platform
            .dispatch(owner)
            .and_then(|owner| owner.exchange().can_have_body().ok())
        {
            return i64::from(present);
        }
        self.platform
            .latch_trap(isoplane_contracts::guest::status::TrapCode::CapabilityViolation);
        0
    }

    pub(super) fn resp_new(&self, payload: &[u8], owner: DispatchId) -> i64 {
        let Some(dispatch) = self.platform.dispatch(owner) else {
            return 0;
        };
        match self.platform.streams().start(
            dispatch.exchange(),
            dispatch.cancelled(),
            payload,
            self.platform
                .context_for(&dispatch)
                .map(OperationContext::executor),
        ) {
            Ok(handle) => i64::from(handle.number()),
            Err(error) => self.response_refused(owner, error),
        }
    }

    fn response_refused(
        &self,
        owner: DispatchId,
        error: crate::wasm_sandbox::streams::ResponseError,
    ) -> i64 {
        use crate::wasm_sandbox::streams::ResponseError;
        let code = match error {
            ResponseError::Cancelled => return 0,
            ResponseError::Malformed(_)
            | ResponseError::NoSuchHandle
            | ResponseError::AlreadyFinished => {
                isoplane_contracts::guest::status::TrapCode::Protocol
            }
            ResponseError::BufferLimit | ResponseError::HandleLimit => {
                isoplane_contracts::guest::status::TrapCode::OutOfMemory
            }
        };
        tracing::warn!(tenant = %self.platform.tenant(), instance = %self.platform.instance(),
            dispatch = owner.number(), %error, "response creation refused");
        self.platform.latch_trap(code);
        0
    }

    fn resp_finish(&self, number: u32) -> i64 {
        let Some(handle) = ResponseHandle::from_guest(number) else {
            return -1;
        };
        match self.platform.streams().finish(&handle) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }
}

impl ServingPlatform {
    /// What the host has to say about a guest log call is a host record, so it
    /// is raised here and not from `guest_log`. Once for each dispatch.
    pub(super) fn log_level_unknown(&self, level: u64) {
        let dispatch = self.platform.current();
        if dispatch.first_unknown_level() {
            tracing::warn!(
                tenant = %self.platform.tenant(),
                app = %self.platform.revision().app,
                version = %self.platform.revision().version,
                instance = %self.platform.instance(),
                dispatch = dispatch.id().number(),
                level,
                "guest log level outside 0..=4 recorded as error"
            );
        }
    }
}

#[cfg(feature = "rust-guests")]
impl ServingPlatform {
    fn trace_span_begin(&self, payload: &[u8]) -> i64 {
        let dispatch = self.platform.current();
        if let Some(id) = self.platform.spans.begin(
            dispatch.id(),
            payload,
            self.platform.slice_clock_ms(),
            *self.platform.resource_limits(),
        ) {
            return i64::from(id.0);
        }
        if dispatch.first_dropped_span() {
            tracing::warn!(tenant = %self.platform.tenant(), instance = %self.platform.instance(),
                dispatch = dispatch.id().number(), span_limit = self.platform.resource_limits().trace_spans,
                name_bytes_limit = self.platform.resource_limits().trace_name_bytes, "guest trace spans truncated");
        }
        0
    }

    fn trace_span_end(&self, id: i32) -> i64 {
        self.platform
            .spans
            .end(super::traces::SpanId(id), self.platform.tenant());
        0
    }
}
