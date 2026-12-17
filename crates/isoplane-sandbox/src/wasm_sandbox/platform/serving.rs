use std::sync::Arc;

use crate::wasm_sandbox::{GuestImport, PlatformServices};
use isoplane_contracts::guest::imports::{self, ImportKind};
use isoplane_contracts::guest::result::*;
use isoplane_contracts::guest::status::TrapCode;

use crate::wasm_sandbox::api::{ControlSignal, Operation, SignalResult};
use crate::wasm_sandbox::api::{
    ExecutionControl, InvocationControl, OperationContext, ResourceOwner,
};
use isoplane_contracts::guest::invocation::{INSTANCE_WORK, INVALID_FUTURE};
use isoplane_contracts::identity::InstanceId;

/// One per instance, moved into the engine at activation.
pub struct ServingPlatform<E: ExecutionControl> {
    execution: Arc<E>,
    native_owner: u64,
}

impl<E: ExecutionControl> ServingPlatform<E> {
    pub fn new(ctx: Arc<E>) -> Self {
        Self {
            execution: ctx,
            native_owner: 0,
        }
    }
    pub fn boxed(ctx: Arc<E>) -> Box<dyn PlatformServices> {
        Box::new(Self::new(ctx))
    }

    #[cfg(feature = "test-util")]
    pub fn execution(&self) -> &Arc<E> {
        &self.execution
    }

    fn work_cancelled(&self, owner: &E::Work) -> bool {
        owner.cancelled() || self.execution.current().cancelled()
    }

    fn native_dispatch(&self) -> Option<Arc<E::Work>> {
        match self.native_owner {
            0 => Some(self.execution.current()),
            INSTANCE_WORK => Some(self.execution.retained()),
            owner => self.execution.dispatch(owner),
        }
    }

    fn request_turn(&self, dispatch: u64) -> u64 {
        let (target, signal) = match dispatch {
            0 => return INVALID_FUTURE,
            INSTANCE_WORK => (self.execution.retained(), ControlSignal::Background),
            id => match self.execution.dispatch(id) {
                Some(owner) => (owner, ControlSignal::Continuation),
                None => return INVALID_FUTURE,
            },
        };
        let Some(ctx) = self.execution.context_for(&target) else {
            return INVALID_FUTURE;
        };
        match ctx.operations.signal(signal) {
            SignalResult::ControlId(id) => id.0,
            SignalResult::BackgroundRequested | SignalResult::Inactive => INVALID_FUTURE,
        }
    }

    /// Launch refusal gives the caller zero and produces no completion.
    fn launch(&self, owner: &E::Work, import: &'static str) -> Option<Operation> {
        let context = self.execution.context_for(owner)?;
        if let Ok(operation) = Operation::begin(context, import) {
            return Some(operation);
        }
        let dispatch = owner.id();
        self.execution.launch_refused();
        tracing::warn!(
            tenant = %self.execution.platform().tenant, instance = %self.execution.platform().instance,
            dispatch, import,
            "pending-futures cap refused an operation"
        );
        None
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn decode<T: serde::de::DeserializeOwned>(&self, payload: &[u8]) -> Option<T> {
        match postcard::from_bytes(payload) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(tenant = %self.execution.platform().tenant, error = %e, "malformed import payload");
                self.execution.platform().latch_trap(TrapCode::Protocol);
                None
            }
        }
    }
}

impl<E: ExecutionControl> PlatformServices for ServingPlatform<E> {
    fn restore_prepared_resources(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), crate::wasm_sandbox::api::BindingError> {
        let now = crate::wasm_sandbox::api::ResourceOwner::runtime(self)
            .map_or_else(tokio::time::Instant::now, |runtime| {
                crate::wasm_sandbox::resources::reactor_now(&runtime)
            });
        self.execution.platform().native_io.lock().restore_prepared(prepared, now).map_err(|error| {
            tracing::warn!(tenant = %self.execution.platform().tenant, instance = %self.execution.platform().instance, %error, "prepared native resources refused");
            crate::wasm_sandbox::api::BindingError::InvalidRequest("invalid prepared native resources")
        })
    }

    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(self.execution.platform().limits.instance_memory_max)
    }

    fn native_io(
        &mut self,
        request: isoplane_contracts::guest::native_io::Request,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        let starts_work = match &request {
            isoplane_contracts::guest::native_io::Request::Timer(duration) => duration.0 != 0,
            isoplane_contracts::guest::native_io::Request::Ready(_)
            | isoplane_contracts::guest::native_io::Request::ErrorMessage(_)
            | isoplane_contracts::guest::native_io::Request::ErrorCode(_)
            | isoplane_contracts::guest::native_io::Request::SocketAddress { .. }
            | isoplane_contracts::guest::native_io::Request::NoDelay { .. }
            | isoplane_contracts::guest::native_io::Request::KeepAlive { .. }
            | isoplane_contracts::guest::native_io::Request::BufferSize { .. }
            | isoplane_contracts::guest::native_io::Request::Shutdown { .. }
            | isoplane_contracts::guest::native_io::Request::Poll(_)
            | isoplane_contracts::guest::native_io::Request::Drop { .. } => false,
            isoplane_contracts::guest::native_io::Request::Network
            | isoplane_contracts::guest::native_io::Request::Resolve { .. }
            | isoplane_contracts::guest::native_io::Request::NextAddress(_)
            | isoplane_contracts::guest::native_io::Request::CreateTcp(_)
            | isoplane_contracts::guest::native_io::Request::Connect { .. }
            | isoplane_contracts::guest::native_io::Request::FinishConnect(_)
            | isoplane_contracts::guest::native_io::Request::Read { .. }
            | isoplane_contracts::guest::native_io::Request::TrySend { .. }
            | isoplane_contracts::guest::native_io::Request::Subscribe(_) => true,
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
        self.execution
            .platform()
            .native_io
            .lock()
            .call(request, self)
    }

    fn call_future(&mut self, call: GuestImport<'_>) -> u64 {
        let def = match imports::lookup(call.import) {
            Some(d) => d,
            None => {
                self.execution
                    .platform()
                    .latch_trap(TrapCode::CapabilityViolation);
                return INVALID_FUTURE;
            }
        };
        match def.kind {
            ImportKind::Future => {}
            ImportKind::Sync => {
                self.execution.platform().latch_trap(TrapCode::Protocol);
                return INVALID_FUTURE;
            }
        };
        if def.name == "dispatch_ready" {
            return self.request_turn(call.scalars[0]);
        }
        let owner = match def.name {
            "req_body_read" => self.execution.dispatch(call.scalars[1]),
            "resp_write" => self
                .execution
                .platform()
                .responses
                .lock()
                .get(call.scalars[0] as u32)
                .and_then(|response| self.execution.dispatch(response.dispatch)),
            _ => Some(self.execution.current()),
        };
        let Some(owner) = owner else {
            return INVALID_FUTURE;
        };
        let Some(operation) = self.launch(&owner, def.name) else {
            return INVALID_FUTURE;
        };
        if self.work_cancelled(&owner) {
            return operation.complete(ResultRecord::Err(FutureError::Cancelled));
        }

        match def.name {
            #[cfg(feature = "rust-guests")]
            crate::wasm_sandbox::resources::DEADLINE_IMPORT => {
                // The count includes the future allocated above.
                let timers = self.execution.platform().native_io.lock().timers(self);
                if timers > isoplane_contracts::guest::native_io::MAX_TIMERS {
                    return operation.complete(ResultRecord::Err(FutureError::Denied(format!(
                        "an instance holds at most {} timers",
                        isoplane_contracts::guest::native_io::MAX_TIMERS
                    ))));
                }
                // SECURITY: side-channel mitigation. Counted from the slice's
                // start, as a native timer is; see `GuestResourceTable`.
                let now = self
                    .execution
                    .platform()
                    .native_io
                    .lock()
                    .slice_start()
                    .unwrap_or_else(tokio::time::Instant::now);
                let Some(deadline) =
                    now.checked_add(std::time::Duration::from_millis(call.scalars[0]))
                else {
                    return operation.complete(ResultRecord::Err(FutureError::Denied(
                        "invalid deadline".into(),
                    )));
                };
                let completion = operation.clone();
                operation.spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    completion.complete(ResultRecord::Ok(Vec::new()));
                });
                operation.id()
            }
            #[cfg(feature = "rust-guests")]
            "http_fetch" => {
                let Some(req) =
                    self.decode::<isoplane_contracts::guest::calls::FetchRequest>(call.payload)
                else {
                    return operation.complete(ResultRecord::Err(FutureError::Denied(
                        "malformed fetch request".into(),
                    )));
                };
                let Some(pending) = self.execution.platform().responses.lock().retain_fetch(req)
                else {
                    return operation.complete(ResultRecord::Err(FutureError::BufferLimit));
                };
                crate::wasm_sandbox::outbound_http::OutboundHttp::new(
                    self,
                    &self.execution.platform().native_io,
                )
                .fetch(operation, pending)
            }
            #[cfg(feature = "rust-guests")]
            "http_body_read" => crate::wasm_sandbox::outbound_http::OutboundHttp::new(
                self,
                &self.execution.platform().native_io,
            )
            .read(operation, call.scalars[0] as u32, call.scalars[1] as u32),
            "req_body_read" => owner.scope().streams.read(operation, call.scalars[0]),
            "resp_write" => owner.scope().streams.write(
                &self.execution.platform().responses,
                operation,
                call.scalars[0] as u32,
                call.payload,
            ),
            other => {
                tracing::error!(import = other, "future-class import with no route");
                operation.complete(ResultRecord::Err(FutureError::Denied(format!(
                    "unrouted import {other}"
                ))))
            }
        }
    }

    fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        let Some(def) = imports::lookup(call.import) else {
            self.execution
                .platform()
                .latch_trap(TrapCode::CapabilityViolation);
            return 0;
        };
        if matches!(def.kind, ImportKind::Future) {
            self.execution.platform().latch_trap(TrapCode::Protocol);
            return 0;
        }
        let ctx = self.execution.platform();

        match def.name {
            "abort" => {
                let msg = String::from_utf8_lossy(call.payload).to_string();
                tracing::warn!(tenant = %ctx.tenant, instance = %ctx.instance, %msg, "guest abort");
                ctx.latch_trap(TrapCode::Panic);
                0
            }
            "log_emit" => self.log_emit(call.payload, call.scalars),
            #[cfg(feature = "rust-guests")]
            "trace_span_begin" => self.trace_span_begin(call.payload),
            #[cfg(feature = "rust-guests")]
            "trace_span_end" => self.trace_span_end(call.scalars),

            "worker_handoff" => i64::from(self.execution.handoff_requested()),
            "native_io_dispatch" => {
                self.native_owner = call.scalars[0];
                0
            }
            "clock_now_coarse" => ctx.slice_clock_ms() as i64,

            "future_cancel" => {
                if let Some(ctx) = self.execution.context_for(&self.execution.current()) {
                    ctx.operations.discard_id(call.scalars[0].into());
                }
                0
            }
            "req_body_can_have_body" => self.req_body_can_have_body(call.scalars[0]),
            "resp_new" => self.resp_new(call.payload, call.scalars[0]),
            "resp_finish" => self.resp_finish(call.scalars),

            other => {
                tracing::error!(import = other, "sync import with no route");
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
            "entropy_fill" => {
                if out.len() > imports::MAX_OUT_BUFFER_BYTES {
                    return Err(BindingError::InvalidRequest(
                        "entropy draw exceeds the output-buffer cap",
                    ));
                }
                crate::wasm_sandbox::platform::entropy::fill(out)
                    .map_err(|error| BindingError::Entropy(std::io::Error::other(error)))?;

                Ok(out.len() as i64)
            }
            "runtime_config_get" => Ok(self.execution.platform().runtime_config_get(out)),
            other => {
                tracing::error!(import = other, "fill import with no route");
                self.execution.platform().latch_trap(TrapCode::Protocol);
                Err(BindingError::Unsupported(other))
            }
        }
    }

    /// Snapshots native timer time and cancellation as the engine enters the guest.
    fn begin_slice(&mut self) {
        self.native_owner = 0;
        self.execution.entering();
    }
    fn enter_grace(&mut self) {
        self.execution.grace();
    }
    fn end_slice(&mut self) {
        self.execution.returned();
    }
    fn slice_clock_ms(&self) -> u64 {
        self.execution.platform().slice_clock_ms()
    }
}

impl<E: ExecutionControl> ResourceOwner for ServingPlatform<E> {
    fn runtime(&self) -> Option<OperationContext> {
        self.execution.context_for(&*self.native_dispatch()?)
    }
    fn tenant(&self) -> &str {
        &self.execution.platform().tenant
    }
    fn instance(&self) -> InstanceId {
        self.execution.platform().instance
    }
    fn reach(&self) -> crate::wasm_sandbox::network::Reach<'_> {
        crate::wasm_sandbox::network::Reach {
            allowlist: self.execution.platform().allowlist.as_deref(),
            exceptions: self.execution.platform().exceptions(),
        }
    }
    fn connection_owner(&self) -> std::io::Result<crate::wasm_sandbox::network::ConnectionOwner> {
        Ok(crate::wasm_sandbox::network::ConnectionOwner::new(
            self.execution.platform().tenant.clone(),
            self.execution.platform().instance,
        )?
        .with_application_limits(&self.execution.platform().limits)
        .with_exceptions(self.execution.platform().owned_exceptions()))
    }
}

impl<E: ExecutionControl> ServingPlatform<E> {
    pub(super) fn req_body_can_have_body(&self, owner: u64) -> i64 {
        if let Some(present) = self
            .execution
            .dispatch(owner)
            .and_then(|owner| owner.scope().streams.can_have_body().ok())
        {
            return i64::from(present);
        }
        self.execution
            .platform()
            .latch_trap(isoplane_contracts::guest::status::TrapCode::CapabilityViolation);
        0
    }

    pub(super) fn resp_new(&self, payload: &[u8], owner: u64) -> i64 {
        let Some(dispatch) = self.execution.dispatch(owner) else {
            return 0;
        };
        match dispatch.scope().streams.start(
            &self.execution.platform().responses,
            payload,
            self.execution.context_for(&dispatch),
        ) {
            Ok(handle) => i64::from(handle),
            Err(error) => self.response_refused(owner, error),
        }
    }

    fn response_refused(
        &self,
        owner: u64,
        error: crate::wasm_sandbox::streams::handles::ResponseError,
    ) -> i64 {
        use crate::wasm_sandbox::streams::handles::ResponseError;
        let code = match error {
            ResponseError::Malformed(_)
            | ResponseError::NoSuchHandle
            | ResponseError::AlreadyFinished => {
                isoplane_contracts::guest::status::TrapCode::Protocol
            }
            ResponseError::BufferLimit | ResponseError::HandleLimit => {
                isoplane_contracts::guest::status::TrapCode::OutOfMemory
            }
        };
        tracing::warn!(tenant = %self.execution.platform().tenant, instance = %self.execution.platform().instance,
            dispatch = owner, %error, "response creation refused");
        self.execution.platform().latch_trap(code);
        0
    }

    pub(super) fn resp_finish(&self, scalars: [u64; 3]) -> i64 {
        let h = scalars[0] as u32;
        match self.execution.platform().responses.lock().finish(h) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }
}

/// The tracing target of the record each guest log line becomes.
pub const GUEST_LOG_TARGET: &str = module_path!();

impl<E: ExecutionControl> ServingPlatform<E> {
    /// Log occupancy is already on the dispatch's meter; the byte cap bounds
    /// volume.
    pub(super) fn log_emit(&self, payload: &[u8], scalars: [u64; 3]) -> i64 {
        let Ok(level @ 0..=4) = u8::try_from(scalars[0]) else {
            self.execution
                .platform()
                .latch_trap(isoplane_contracts::guest::status::TrapCode::Protocol);
            return 0;
        };
        let n = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let previous = self
            .execution
            .current()
            .scope()
            .log_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_add(n))
            })
            .expect("the update closure always returns Some");
        if previous.checked_add(n).is_none_or(|used| {
            used > self
                .execution
                .platform()
                .guest_resources
                .log_bytes_per_dispatch
        }) {
            return 0;
        }
        let fields = String::from_utf8_lossy(payload).to_string();
        tracing::info!(
            target: GUEST_LOG_TARGET,
            tenant = %self.execution.platform().tenant,
            app = %self.execution.platform().module.app,
            version = %self.execution.platform().module.version,
            at_ms = self.execution.platform().slice_clock_ms(),
            module = %self.execution.platform().module,
            instance = %self.execution.platform().instance,
            dispatch = self.execution.current().id(),
            level,
            %fields,
            "guest log"
        );

        0
    }
}

#[cfg(feature = "rust-guests")]
impl<E: ExecutionControl> ServingPlatform<E> {
    fn trace_span_begin(&self, payload: &[u8]) -> i64 {
        let dispatch = self.execution.current();
        if let Some(id) = self.execution.platform().spans.lock().begin(
            dispatch.id(),
            payload,
            self.execution.platform().slice_clock_ms(),
            self.execution.platform().guest_resources,
        ) {
            return i64::from(id);
        }
        let dropped = dispatch
            .scope()
            .trace_dropped
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            })
            .expect("the update closure always returns Some");
        if dropped == 0 {
            tracing::warn!(tenant = %self.execution.platform().tenant, instance = %self.execution.platform().instance,
                dispatch = dispatch.id(), span_limit = self.execution.platform().guest_resources.trace_spans,
                name_bytes_limit = self.execution.platform().guest_resources.trace_name_bytes, "guest trace spans truncated");
        }
        0
    }

    fn trace_span_end(&self, scalars: [u64; 3]) -> i64 {
        let id = scalars[0] as i32;
        if let Some(span) = self.execution.platform().spans.lock().end(id) {
            tracing::debug!(tenant = %self.execution.platform().tenant, dispatch = span.dispatch, span = %span.name, began_ms = span.began_ms, "span end");
        }
        0
    }
}

use std::sync::atomic::Ordering;
