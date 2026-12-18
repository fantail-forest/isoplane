//! A context exists only for the duration of one synchronous import.
//! A nested allocation can grow memory, so obtain a fresh view for every copy.
use super::{region, AbiFault};
use crate::wasm_sandbox::{platform::PlatformAbstractionLayer, store::context::StoreState};
use anyhow::Result;

/// Guest memory access for both the execution engine and the initializer.
/// Allocation and deallocation invoke the guest's allocator, never a host resource table.
pub(in crate::wasm_sandbox) trait Memory {
    /// Preflight the complete output before any allocation or cursor change.
    fn check(&mut self, ptr: u32, len: usize) -> Result<(), AbiFault>;
    /// Copy bytes from guest memory, rejecting out-of-bounds addresses.
    fn read(&mut self, pointer: u32, bytes: &mut [u8]) -> Result<()>;
    /// Copy bytes into guest memory, rejecting out-of-bounds addresses.
    fn write(&mut self, pointer: u32, bytes: &[u8]) -> Result<()>;
    /// Allocate guest memory aligned to at least four bytes.
    fn allocate(&mut self, size_bytes: u32) -> Result<u32>;
    /// Release an allocation of `size_bytes` through the guest allocator.
    fn free(&mut self, pointer: u32, size_bytes: u32) -> Result<()>;
}

pub(in crate::wasm_sandbox) struct ImportContext<'a> {
    caller: wasmtime::Caller<'a, StoreState>,
}

impl<'a> ImportContext<'a> {
    pub(in crate::wasm_sandbox) fn new(caller: wasmtime::Caller<'a, StoreState>) -> Self {
        Self { caller }
    }

    pub(in crate::wasm_sandbox) fn platform(
        &mut self,
    ) -> Result<&mut PlatformAbstractionLayer, AbiFault> {
        self.caller
            .data_mut()
            .platform_mut()
            .ok_or(AbiFault::InvalidStatus("unbound store"))
    }

    pub(in crate::wasm_sandbox) fn clock_ms(&self) -> u64 {
        self.caller.data().clock_ms
    }
    pub(in crate::wasm_sandbox) fn advance_clock(&mut self, ms: u64) {
        self.caller.data_mut().clock_ms = self.clock_ms().max(ms);
    }
    pub(in crate::wasm_sandbox) fn memory_limit(&self) -> u64 {
        self.caller.data().limits.memory_limit_bytes as u64
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn defer_grace(&mut self, deferred: bool) {
        self.caller.data_mut().unsafe_to_trap = deferred;
    }

    fn memory(&mut self) -> Result<wasmtime::Memory, AbiFault> {
        self.caller
            .data()
            .memory
            .or_else(|| {
                self.caller
                    .get_export("memory")
                    .and_then(wasmtime::Extern::into_memory)
            })
            .ok_or(AbiFault::InvalidMemory("guest has no exported memory"))
    }

    /// Split the store and its checked byte range. Neither borrow can survive
    /// another guest call or asynchronous suspension.
    pub(in crate::wasm_sandbox) fn window(
        &mut self,
        ptr: usize,
        len: usize,
    ) -> Result<(&mut PlatformAbstractionLayer, &mut [u8]), AbiFault> {
        let (data, state) = self.memory()?.data_and_store_mut(&mut self.caller);
        let span = region(ptr, len, data.len())?;
        let platform = state
            .platform_mut()
            .ok_or(AbiFault::InvalidStatus("unbound store"))?;
        Ok((platform, &mut data[span]))
    }
}

impl Memory for ImportContext<'_> {
    fn check(&mut self, ptr: u32, len: usize) -> Result<(), AbiFault> {
        region(ptr as usize, len, self.memory()?.data_size(&self.caller))?;
        Ok(())
    }

    fn read(&mut self, pointer: u32, bytes: &mut [u8]) -> Result<()> {
        let data = self.memory()?.data(&self.caller);
        bytes.copy_from_slice(&data[region(pointer as usize, bytes.len(), data.len())?]);
        Ok(())
    }

    fn write(&mut self, pointer: u32, bytes: &[u8]) -> Result<()> {
        let data = self.memory()?.data_mut(&mut self.caller);
        let target = region(pointer as usize, bytes.len(), data.len())?;
        data[target].copy_from_slice(bytes);
        Ok(())
    }

    fn allocate(&mut self, size_bytes: u32) -> Result<u32> {
        let pointer = if let Some(function) = self
            .caller
            .get_export(isoplane_contracts::guest::exports::FS_ALLOC)
            .and_then(wasmtime::Extern::into_func)
        {
            function
                .typed::<i32, i32>(&self.caller)?
                .call(&mut self.caller, size_bytes as i32)? as u32
        } else {
            let function = self
                .caller
                .get_export("cabi_realloc")
                .and_then(wasmtime::Extern::into_func)
                .ok_or(AbiFault::InvalidStatus("guest has no allocator export"))?;
            function
                .typed::<(i32, i32, i32, i32), i32>(&self.caller)?
                .call(&mut self.caller, (0, 0, 4, size_bytes as i32))? as u32
        };
        if pointer == 0 && size_bytes > 0 {
            return Err(AbiFault::Allocation(size_bytes as usize).into());
        }
        self.check(pointer, size_bytes as usize)?;
        Ok(pointer)
    }
    fn free(&mut self, pointer: u32, size_bytes: u32) -> Result<()> {
        if let Some(function) = self
            .caller
            .get_export(isoplane_contracts::guest::exports::FS_FREE)
            .and_then(wasmtime::Extern::into_func)
        {
            function
                .typed::<i32, ()>(&self.caller)?
                .call(&mut self.caller, pointer as i32)?;
            return Ok(());
        }
        let function = self
            .caller
            .get_export("cabi_realloc")
            .and_then(wasmtime::Extern::into_func)
            .ok_or(AbiFault::InvalidStatus("guest has no allocator export"))?;
        function
            .typed::<(i32, i32, i32, i32), i32>(&self.caller)?
            .call(&mut self.caller, (pointer as i32, size_bytes as i32, 4, 0))?;
        Ok(())
    }
}
