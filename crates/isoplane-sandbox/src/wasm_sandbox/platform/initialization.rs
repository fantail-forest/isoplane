//! Initializer-specific PAL. A baseline has no private settings, application
//! filesystem, entropy source or operation scope.
use crate::wasm_sandbox::api::{BindingError, GuestImport, InitializationBindings};
use crate::wasm_sandbox::{
    api::{
        ApplicationInitialization, ApplicationSource, CaptureError, PreparationId,
        PreparationOperations,
    },
    GuestFileSystem,
};
use isoplane_providers::application_secret_source::GuestSettings;
use parking_lot::Mutex;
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

struct Transcript {
    settings: GuestSettings,
    logs: Vec<GuestLog>,
    remaining_log_bytes: usize,
}

#[derive(Clone)]
pub(in crate::wasm_sandbox) struct InitializationPlatform {
    io: Option<Arc<dyn PreparationOperations>>,
    state: Arc<Mutex<Transcript>>,
    memory_limit_bytes: u64,
    permits_entropy: bool,
}
impl InitializationBindings for InitializationPlatform {
    fn permits_entropy(&self) -> bool {
        self.permits_entropy
    }
    fn permits_io(&self) -> bool {
        self.io.is_some()
    }
    fn native_io(
        &mut self,
        request: isoplane_contracts::guest::native_io::Request,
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
    fn slice_clock_ms(&self) -> u64 {
        if self.io.is_some() {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis() as u64)
        } else {
            0
        }
    }

    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(self.memory_limit_bytes)
    }

    fn begin_slice(&mut self) {
        if let Some(io) = &self.io {
            io.begin_slice();
        }
    }

    fn call_sync(&mut self, call: GuestImport<'_>) -> Result<i64, BindingError> {
        let mut state = self.state.lock();
        match call.import {
            "log_emit" => {
                let length = call.payload.len().min(state.remaining_log_bytes);
                if length > 0 {
                    state.logs.push(GuestLog {
                        level: call.scalars[0],
                        line: String::from_utf8_lossy(&call.payload[..length]).into_owned(),
                    });
                    state.remaining_log_bytes -= length;
                }
                Ok(0)
            }
            _ => Err(BindingError::Unsupported(call.import)),
        }
    }
    fn call_fill(&mut self, call: GuestImport<'_>, output: &mut [u8]) -> Result<i64, BindingError> {
        let state = self.state.lock();
        match call.import {
            "runtime_config_get" => Ok(state.settings.fill(output)),
            "entropy_fill" if self.permits_entropy => {
                crate::wasm_sandbox::platform::entropy::fill(output)
                    .map_err(|error| BindingError::Entropy(std::io::Error::other(error)))?;
                Ok(output.len() as i64)
            }
            _ => Err(BindingError::Unsupported(call.import)),
        }
    }
}

impl InitializationPlatform {
    pub(in crate::wasm_sandbox) fn runtime(memory_limit_bytes: u64, log_bytes: usize) -> Self {
        Self {
            io: None,
            state: Arc::new(Mutex::new(Transcript {
                settings: GuestSettings::default(),
                logs: vec![],
                remaining_log_bytes: log_bytes,
            })),
            memory_limit_bytes,
            permits_entropy: false,
        }
    }

    pub(in crate::wasm_sandbox) fn application(
        owner: PreparationId,
        input: ApplicationInitialization,
    ) -> Result<(Self, ApplicationSource, GuestFileSystem), CaptureError> {
        if input
            .io
            .as_ref()
            .is_some_and(|io| io.owner() != owner.instance())
        {
            return Err(CaptureError::InvalidRequest(
                "operation scope does not belong to this attempt",
            ));
        }
        Ok((
            Self {
                io: input.io,
                state: Arc::new(Mutex::new(Transcript {
                    settings: input.settings,
                    logs: vec![],
                    remaining_log_bytes: input.log_bytes,
                })),
                memory_limit_bytes: input.memory_limit,
                permits_entropy: true,
            },
            input.source,
            input.files,
        ))
    }

    /// Restore verification instantiates memory only. The probe has the
    /// same memory ceiling with no application settings or I/O authority.
    pub(in crate::wasm_sandbox) fn probe(&self) -> Self {
        Self::runtime(self.memory_limit_bytes, 0)
    }

    pub(in crate::wasm_sandbox) fn logs(&self) -> Vec<String> {
        self.state
            .lock()
            .logs
            .iter()
            .map(|log| log.line.clone())
            .collect()
    }

    pub(in crate::wasm_sandbox) fn failure(&self, detail: String) -> String {
        with_guest_logs(detail, self.state.lock().logs.iter())
    }

    pub(in crate::wasm_sandbox) fn resources(
        &self,
    ) -> Result<isoplane_contracts::guest::native_io::PreparedResources, CaptureError> {
        let Some(io) = &self.io else {
            return Ok(Default::default());
        };
        io.finish().map_err(|error| {
            let state = self.state.lock();
            let warnings = state.logs.iter().filter(|log| log.level >= WARNING);
            CaptureError::UnsupportedResource(with_guest_logs(error.to_string(), warnings))
        })
    }
}
