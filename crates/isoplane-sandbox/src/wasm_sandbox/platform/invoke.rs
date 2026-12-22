//! Checked service invocation. The single borrow of an import context
//! identifies the store and bounds the lifetime of all borrowed input.
use super::{canonical, GuestImport, ImportScope, PlatformAbstractionLayer};
use crate::wasm_sandbox::{
    abi::{AbiFault, ImportContext},
    api::OperationId,
};
use isoplane_contracts::guest::imports::{
    HostImport, ImportKind, MAX_ABORT_MESSAGE_BYTES, MAX_IN_BUFFER_BYTES, MAX_OUT_BUFFER_BYTES,
};
use wasmtime::Result;

mod arguments;
pub(in crate::wasm_sandbox) use arguments::HostCall;
use arguments::{Arguments, Buffer};

pub(in crate::wasm_sandbox) enum HostResult {
    /// Includes canonical operation results written to the guest's return area.
    Immediate(u64),
    Pending(OperationId),
    /// No operation was registered, so the guest must not wait for a wake.
    Refused,
}

impl PlatformAbstractionLayer {
    pub(in crate::wasm_sandbox) fn invoke(
        ctx: &mut ImportContext<'_>,
        call: HostCall<'_>,
    ) -> Result<HostResult> {
        let ImportScope(platform) = ctx.scope()?;
        let HostCall {
            operation,
            arguments,
        } = call;
        platform.authorize(operation)?;
        let (scalars, buffer) = match arguments {
            Arguments::Native(definition, values) => {
                return canonical::call(ctx, definition, values)
                    .map(HostResult::Immediate)
                    .map_err(wasmtime::Error::from_anyhow);
            }
            Arguments::Service(scalars, buffer) => (scalars, buffer),
        };
        match operation {
            HostImport::MemoryLimitBytes => return Ok(HostResult::Immediate(ctx.memory_limit())),
            HostImport::SocketCall | HostImport::PollCall => {
                return canonical::packet(
                    ctx,
                    operation,
                    scalars[0] as u32,
                    scalars[1] as u32,
                    scalars[2] as u32,
                )
                .map(HostResult::Immediate)
                .map_err(wasmtime::Error::from_anyhow)
            }
            HostImport::FilesystemCall => {
                let files = platform.files.clone();
                let request = crate::wasm_sandbox::filesystem::FileRequest::decode(
                    ctx,
                    scalars[0] as u32,
                    scalars[1] as u32,
                    scalars[2] as u32,
                )?;
                files.apply(request).map_err(wasmtime::Error::from_anyhow)?;
                return Ok(HostResult::Immediate(0));
            }
            HostImport::ClockNowCoarse => return Ok(HostResult::Immediate(ctx.clock_ms())),
            #[cfg(feature = "rust-guests")]
            HostImport::UnsafeToTrap => {
                ctx.defer_grace(scalars[0] != 0);
                return Ok(HostResult::Immediate(0));
            }
            _ => {}
        }

        let mut call = GuestImport {
            import: operation,
            payload: &[],
            scalars,
        };
        let platform = match buffer {
            Buffer::None => platform,
            Buffer::Input(ptr, len) if operation == HostImport::Abort => {
                // Best effort only. The bounded diagnostic stays private.
                let bytes = ctx.bytes(ptr, len).unwrap_or_default();
                let message =
                    String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ABORT_MESSAGE_BYTES)])
                        .into_owned();
                return Err(AbiFault::Abort(message).into());
            }
            Buffer::Input(ptr, len) => {
                // Response writes reserve their own instance byte budget.
                if !matches!(operation, HostImport::RespNew | HostImport::RespWrite)
                    && len > MAX_IN_BUFFER_BYTES
                {
                    return Err(AbiFault::InvalidMemory("input exceeds the host byte cap").into());
                }
                let (ImportScope(platform), input) = ctx.window(ptr as usize, len)?;
                call.payload = input;
                platform
            }
            Buffer::Output(ptr, cap) => {
                if cap > MAX_OUT_BUFFER_BYTES {
                    return Err(AbiFault::InvalidMemory("output exceeds the host byte cap").into());
                }
                let (ImportScope(platform), target) = ctx.window(ptr as usize, cap)?;
                return platform.fill(call, target);
            }
        };
        match operation.definition().kind {
            ImportKind::Sync => Ok(HostResult::Immediate(platform.call_sync(call)? as u64)),
            ImportKind::Future => {
                let id = platform.call_future(call)?;
                let clock = platform.slice_clock_ms();
                ctx.advance_clock(clock);
                Ok(id.map_or(HostResult::Refused, HostResult::Pending))
            }
        }
    }

    /// A short or failed entropy draw cannot partially change guest memory.
    /// Other outputs may report a logical length larger than their window.
    fn fill(&mut self, call: GuestImport<'_>, target: &mut [u8]) -> Result<HostResult> {
        let exact = call.import == HostImport::EntropyFill;
        let mut output = std::mem::take(&mut self.scratch);
        output.clear();
        output.resize(target.len(), 0);
        let length = self.call_fill(call, &mut output)? as u64;
        if exact && length != target.len() as u64 {
            return Err(
                AbiFault::InvalidStatus("host could not fill the requested entropy draw").into(),
            );
        }
        target.copy_from_slice(&output);
        self.scratch = output;
        Ok(HostResult::Immediate(length))
    }
}
