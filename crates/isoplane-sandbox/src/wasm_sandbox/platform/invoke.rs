//! Checked service invocation. The single borrow of an import context
//! identifies the store and bounds the lifetime of all borrowed input.
use super::{canonical, GuestImport, PlatformAbstractionLayer};
use crate::wasm_sandbox::{
    abi::{layout, AbiFault, DeclaredImport, ImportContext},
    api::OperationId,
};
use isoplane_contracts::guest::imports::{
    BufSpec, HostImport, ImportKind, MAX_ABORT_MESSAGE_BYTES, MAX_IN_BUFFER_BYTES,
    MAX_OUT_BUFFER_BYTES,
};
use wasmtime::Result;

/// Wasmtime checked the arity and scalar types against this declaration.
/// The platform must still authorize the service and check its memory windows.
pub(in crate::wasm_sandbox) struct HostCall<'a> {
    pub(in crate::wasm_sandbox) import: DeclaredImport,
    pub(in crate::wasm_sandbox) arguments: &'a [u64],
}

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
        let raw = call.arguments;
        let def = match call.import {
            DeclaredImport::Native(pal) => {
                let operation = pal.operation;
                ctx.platform()?.authorize(operation.service)?;
                return canonical::call(ctx, operation, raw)
                    .map(HostResult::Immediate)
                    .map_err(wasmtime::Error::from_anyhow);
            }
            DeclaredImport::Service(def) => def,
        };
        ctx.platform()?.authorize(def.operation)?;
        match def.operation {
            HostImport::MemoryLimitBytes => return Ok(HostResult::Immediate(ctx.memory_limit())),
            HostImport::SocketCall | HostImport::PollCall => {
                return canonical::packet(
                    ctx,
                    def.operation,
                    raw[0] as u32,
                    raw[1] as u32,
                    raw[2] as u32,
                )
                .map(HostResult::Immediate)
                .map_err(wasmtime::Error::from_anyhow)
            }
            HostImport::FilesystemCall => {
                let files = ctx.platform()?.files.clone();
                let mut request = crate::wasm_sandbox::filesystem::FileRequest::decode(
                    ctx,
                    raw[0] as u32,
                    raw[1] as u32,
                    raw[2] as u32,
                )?;
                let result = files.apply(&mut request);
                request
                    .deliver(result)
                    .map_err(wasmtime::Error::from_anyhow)?;
                return Ok(HostResult::Immediate(0));
            }
            HostImport::ClockNowCoarse => return Ok(HostResult::Immediate(ctx.clock_ms())),
            #[cfg(feature = "rust-guests")]
            HostImport::UnsafeToTrap => {
                ctx.defer_grace(raw[0] != 0);
                return Ok(HostResult::Immediate(0));
            }
            HostImport::Abort => {
                // Best effort only. The bounded diagnostic stays private.
                let bytes = ctx
                    .window(raw[0] as usize, raw[1] as usize)
                    .map(|(_, bytes)| &*bytes)
                    .unwrap_or_default();
                let message =
                    String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ABORT_MESSAGE_BYTES)])
                        .into_owned();
                return Err(AbiFault::Abort(message).into());
            }
            _ => {}
        }

        let mut call = GuestImport {
            import: def.operation,
            payload: &[],
            scalars: layout::scalars_of(def, raw),
        };
        let platform = match def.buf {
            BufSpec::None => ctx.platform()?,
            BufSpec::In(i) => {
                let i = usize::from(i);
                let (ptr, len) = (raw[i] as usize, raw[i + 1] as usize);
                // Response writes reserve their own instance byte budget.
                if !matches!(def.operation, HostImport::RespNew | HostImport::RespWrite)
                    && len > MAX_IN_BUFFER_BYTES
                {
                    return Err(AbiFault::InvalidMemory("input exceeds the host byte cap").into());
                }
                let (platform, input) = ctx.window(ptr, len)?;
                call.payload = input;
                platform
            }
            BufSpec::Out(i) => {
                let i = usize::from(i);
                let (ptr, cap) = (raw[i] as usize, raw[i + 1] as usize);
                if cap > MAX_OUT_BUFFER_BYTES {
                    return Err(AbiFault::InvalidMemory("output exceeds the host byte cap").into());
                }
                let (platform, target) = ctx.window(ptr, cap)?;
                return platform.fill(call, target);
            }
        };
        match def.kind {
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
