//! Initializer-specific PAL. A baseline has no private settings, application
//! filesystem, entropy source or operation scope.
use super::{BindingError, GuestImport, NativeRequest, PlatformAbstractionLayer, Services};
use crate::wasm_sandbox::{
    api::{CaptureError, InitializationRecord, PreparationId, PreparationOperations},
    image::application::InitializationSettings,
};
use isoplane_contracts::guest::imports::HostImport;
use isoplane_providers::application_secret_source::GuestSettings;
use std::sync::Arc;

/// `log_emit` severities run from trace at 0 to error at 4.
const WARNING: u64 = 3;

/// A line the guest logged, at the severity it gave.
struct GuestLog {
    level: u64,
    line: String,
}

/// The most a failure's detail keeps of what a guest logged.
const DETAIL_CHARACTERS: usize = 4096;

/// `detail` followed by `logs`, latest first: the result is bounded, so the
/// latest diagnosis comes before older context.
fn with_guest_logs<'a>(
    mut detail: String,
    logs: impl DoubleEndedIterator<Item = &'a GuestLog>,
) -> String {
    for log in logs.rev() {
        detail.push_str("\n  guest log: ");
        detail.push_str(log.line.trim_end());
    }
    detail.chars().take(DETAIL_CHARACTERS).collect()
}

pub(in crate::wasm_sandbox) struct InitializationPlatform {
    io: Option<Arc<PreparationOperations>>,
    settings: GuestSettings,
    logs: Vec<GuestLog>,
    remaining_log_bytes: usize,
    memory_limit_bytes: u64,
    permits_entropy: bool,
}

impl InitializationPlatform {
    pub(super) fn memory_limit_bytes(&self) -> u64 {
        self.memory_limit_bytes
    }

    pub(super) fn permits_entropy(&self) -> bool {
        self.permits_entropy
    }
    pub(super) fn permits_io(&self) -> bool {
        self.io.is_some()
    }
    pub(super) fn native_io(
        &mut self,
        request: NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        self.io
            .as_ref()
            .ok_or_else(|| {
                isoplane_contracts::guest::native_io::Error::Denied(
                    "initialization I/O is disabled".into(),
                )
            })?
            .call(request)
    }
    pub(super) fn slice_clock_ms(&self) -> u64 {
        if self.io.is_some() {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis() as u64)
        } else {
            0
        }
    }

    pub(super) fn begin_slice(&mut self) {
        if let Some(io) = &self.io {
            io.begin_slice();
        }
    }

    pub(super) fn call_sync(&mut self, call: GuestImport<'_>) -> Result<i64, BindingError> {
        match call.import {
            HostImport::LogEmit => {
                let length = call.payload.len().min(self.remaining_log_bytes);
                if length > 0 {
                    self.logs.push(GuestLog {
                        level: call.scalars[0],
                        line: String::from_utf8_lossy(&call.payload[..length]).into_owned(),
                    });
                    self.remaining_log_bytes -= length;
                }
                Ok(0)
            }
            _ => Err(BindingError::Unsupported(call.import.name())),
        }
    }
    pub(super) fn call_fill(
        &mut self,
        call: GuestImport<'_>,
        output: &mut [u8],
    ) -> Result<i64, BindingError> {
        match call.import {
            HostImport::RuntimeConfigGet => Ok(self.settings.fill(output)),
            HostImport::EntropyFill if self.permits_entropy => {
                crate::wasm_sandbox::platform::entropy::fill(output)
                    .map_err(|error| BindingError::Entropy(std::io::Error::other(error)))?;
                Ok(output.len() as i64)
            }
            _ => Err(BindingError::Unsupported(call.import.name())),
        }
    }
}

impl InitializationPlatform {
    pub(in crate::wasm_sandbox) fn runtime(memory_limit_bytes: u64, log_bytes: usize) -> Self {
        Self {
            io: None,
            settings: GuestSettings::default(),
            logs: vec![],
            remaining_log_bytes: log_bytes,
            memory_limit_bytes,
            permits_entropy: false,
        }
    }

    pub(in crate::wasm_sandbox) fn application(
        owner: PreparationId,
        io: Option<Arc<PreparationOperations>>,
        settings: InitializationSettings,
    ) -> Result<Self, CaptureError> {
        if io.as_ref().is_some_and(|scope| scope.owner() != owner) {
            return Err(CaptureError::InvalidRequest(
                "operation scope does not belong to this attempt",
            ));
        }
        Ok(Self {
            io,
            settings: settings.values,
            logs: vec![],
            remaining_log_bytes: settings.log_bytes,
            memory_limit_bytes: settings.memory_limit,
            permits_entropy: true,
        })
    }

    fn finish(
        self,
        calls: Vec<isoplane_contracts::lifecycle::CapabilityCount>,
    ) -> Result<InitializationRecord, CaptureError> {
        let resources = match self.io {
            Some(io) => io.finish().map_err(|error| {
                let warnings = self.logs.iter().filter(|log| log.level >= WARNING);
                CaptureError::UnsupportedResource(with_guest_logs(error.to_string(), warnings))
            })?,
            None => Default::default(),
        };
        Ok(InitializationRecord {
            memory_limit_bytes: self.memory_limit_bytes,
            resources,
            calls,
            logs: self.logs.into_iter().map(|log| log.line).collect(),
        })
    }
}

impl PlatformAbstractionLayer {
    pub(in crate::wasm_sandbox) fn initialization_failure(&self, detail: String) -> String {
        match &self.services {
            Services::Initialization(host) => with_guest_logs(detail, host.logs.iter()),
            _ => detail,
        }
    }

    pub(in crate::wasm_sandbox) fn finish_initialization(
        self,
    ) -> Result<InitializationRecord, CaptureError> {
        let calls = self.initialization_calls();
        match self.services {
            Services::Initialization(host) => host.finish(calls),
            _ => Err(CaptureError::InvalidRequest(
                "capture requires a private initialization",
            )),
        }
    }
}
