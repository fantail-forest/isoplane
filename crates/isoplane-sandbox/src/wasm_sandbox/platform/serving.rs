use super::InstancePlatform;
use super::NativeRequest;
use std::sync::Arc;

use super::{BindingError, GuestImport};
#[cfg(feature = "rust-guests")]
use crate::wasm_sandbox::resources::BodyHandle;
use crate::wasm_sandbox::ResponseHandle;
use isoplane_contracts::guest::imports::{HostImport, ImportKind};
use isoplane_contracts::guest::status::TrapCode;

#[cfg(feature = "test-util")]
use crate::wasm_sandbox::api::NativeIo;
use isoplane_contracts::identity::{DispatchId, OperationId};
use isoplane_contracts::streams::StreamError;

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

    #[cfg(feature = "rust-guests")]
    fn decode_fetch(
        &self,
        payload: &[u8],
    ) -> Option<isoplane_contracts::guest::calls::FetchRequest> {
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

impl ServingPlatform {
    pub(super) fn restore_prepared_resources(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), BindingError> {
        self.platform.restore_resources(self.native_owner, prepared)
    }

    pub(super) fn memory_limit_bytes(&self) -> u64 {
        self.platform.limits().instance_memory_max
    }

    pub(super) fn native_io(
        &mut self,
        request: NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        self.platform.apply_native(self.native_owner, request)
    }

    pub(super) fn call_future(&mut self, call: GuestImport<'_>) -> Option<OperationId> {
        match call.import {
            HostImport::DispatchReady => self
                .platform
                .request_turn(DispatchId::from_number(call.scalars[0])),
            HostImport::ReqBodyRead => self.platform.read_request(
                DispatchId::from_number(call.scalars[1]),
                call.scalars[0] as i32,
            ),
            HostImport::RespWrite => self.platform.write_response(
                ResponseHandle::from_guest(call.scalars[0] as u32)?,
                call.payload,
            ),
            #[cfg(feature = "rust-guests")]
            HostImport::ClockDeadlineIn => self
                .platform
                .deadline(std::time::Duration::from_millis(call.scalars[0])),
            #[cfg(feature = "rust-guests")]
            HostImport::HttpFetch => self.platform.fetch(|| self.decode_fetch(call.payload)),
            #[cfg(feature = "rust-guests")]
            HostImport::HttpBodyRead => self
                .platform
                .read_body(BodyHandle(call.scalars[0] as u32), call.scalars[1] as u32),
            _ => {
                self.platform.latch_trap(TrapCode::Protocol);
                None
            }
        }
    }

    pub(super) fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        match call.import {
            HostImport::LogEmit => self.log_emit(call.payload, call.scalars),
            #[cfg(feature = "rust-guests")]
            HostImport::TraceSpanBegin => self
                .platform
                .begin_trace(call.payload)
                .map_or(0, |id| i64::from(id.0)),
            #[cfg(feature = "rust-guests")]
            HostImport::TraceSpanEnd => {
                self.platform
                    .end_trace(super::traces::SpanId(call.scalars[0] as i32));
                0
            }

            HostImport::WorkerHandoff => i64::from(self.platform.handoff_requested()),
            HostImport::NativeIoDispatch => {
                self.native_owner = DispatchId::from_number(call.scalars[0]);
                0
            }

            HostImport::FutureCancel => {
                self.platform.cancel_operation(call.scalars[0].into());
                0
            }
            HostImport::ReqBodyCanHaveBody => {
                self.req_body_can_have_body(DispatchId::from_number(call.scalars[0]))
            }
            HostImport::RespNew => {
                self.resp_new(call.payload, DispatchId::from_number(call.scalars[0]))
            }
            HostImport::RespFinish => self.resp_finish(call.scalars[0] as u32),

            other if matches!(other.definition().kind, ImportKind::Future) => {
                self.platform.latch_trap(TrapCode::Protocol);
                0
            }
            other => {
                tracing::error!(import = other.name(), "sync import with no route");
                self.platform.latch_trap(TrapCode::CapabilityViolation);
                0
            }
        }
    }

    /// The host writes into a host-side buffer and the engine copies it in, so
    /// no host pointer enters guest memory.
    pub(super) fn call_fill(
        &mut self,
        call: GuestImport<'_>,
        out: &mut [u8],
    ) -> Result<i64, BindingError> {
        match call.import {
            HostImport::EntropyFill => super::entropy::fill(out),
            HostImport::RuntimeConfigGet => Ok(self.platform.runtime_config_get(out)),
            other => {
                tracing::error!(import = other.name(), "fill import with no route");
                self.platform.latch_trap(TrapCode::Protocol);
                Err(BindingError::Unsupported(other.name()))
            }
        }
    }

    /// Snapshots native timer time and cancellation as the engine enters the guest.
    pub(super) fn begin_slice(&mut self) {
        self.native_owner = DispatchId::NONE;
        self.platform.begin_slice();
    }
    pub(super) fn enter_grace(&mut self) {
        let scope = self.platform.current();
        if scope.id() != DispatchId::BACKGROUND && scope.request_cancellation() {
            tracing::debug!(
                tenant = %self.platform.tenant(), instance = %self.platform.instance(),
                dispatch = scope.id().number(),
                "dispatch entered its grace window: cancellation requested"
            );
        }
    }
    pub(super) fn end_slice(&mut self) {
        self.platform.current().deliver_cancellation();
    }
    pub(super) fn slice_clock_ms(&self) -> u64 {
        self.platform.slice_clock_ms()
    }
}

#[cfg(feature = "test-util")]
impl ServingPlatform {
    pub fn instance(&self) -> isoplane_contracts::identity::InstanceId {
        self.platform.instance()
    }
    pub(super) fn test_native_io<T>(&self, call: impl FnOnce(NativeIo<'_>) -> T) -> T {
        self.platform.with_native_fixture(self.native_owner, call)
    }
}

impl ServingPlatform {
    fn req_body_can_have_body(&self, owner: DispatchId) -> i64 {
        if let Some(present) = self.platform.can_have_body(owner) {
            return i64::from(present);
        }
        self.platform
            .latch_trap(isoplane_contracts::guest::status::TrapCode::CapabilityViolation);
        0
    }

    fn resp_new(&self, payload: &[u8], owner: DispatchId) -> i64 {
        match self.platform.start_response(owner, payload) {
            Ok(handle) => i64::from(handle.number()),
            Err(error) => self.response_refused(owner, error),
        }
    }

    fn response_refused(&self, owner: DispatchId, error: StreamError) -> i64 {
        let code = match error {
            StreamError::Cancelled | StreamError::Timeout | StreamError::Transport(_) => return 0,
            StreamError::InvalidHead | StreamError::Closed => TrapCode::Protocol,
            StreamError::Quota => TrapCode::OutOfMemory,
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
