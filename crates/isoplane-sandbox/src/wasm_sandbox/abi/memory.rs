//! A context exists only for the duration of one synchronous import.
//! A nested allocation can grow memory, so obtain a fresh view for every copy.
use super::{region, AbiFault};
use crate::wasm_sandbox::{platform::PlatformAbstractionLayer, store::context::StoreState};
use anyhow::Result;
use wasmtime::TypedFunc;

type Reallocate = TypedFunc<(i32, i32, i32, i32), i32>;

/// The same Wasmtime instance owns these entry points for the full lifetime
/// of its mapping. Keep handles, never a borrow of the linear memory.
pub(in crate::wasm_sandbox) struct MemoryExports {
    linear: wasmtime::Memory,
    allocate: Option<TypedFunc<i32, i32>>,
    free: Option<TypedFunc<i32, ()>>,
    fallback: wasmtime::Result<Option<Reallocate>>,
}

impl MemoryExports {
    pub(in crate::wasm_sandbox) fn new(
        linear: wasmtime::Memory,
        allocate: Option<TypedFunc<i32, i32>>,
        free: Option<TypedFunc<i32, ()>>,
        fallback: wasmtime::Result<Option<Reallocate>>,
    ) -> Self {
        Self {
            linear,
            allocate,
            free,
            fallback,
        }
    }

    // A module may export an unrelated function under the legacy name.
    // Its signature matters only when a filesystem call needs the fallback.
    fn fallback(&self) -> Result<Reallocate> {
        self.fallback
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .clone()
            .ok_or_else(|| AbiFault::InvalidStatus("guest has no allocator export").into())
    }
}

/// Guest memory access for both the execution engine and the initializer.
/// Allocation and deallocation invoke the guest's allocator, never a host resource table.
pub(in crate::wasm_sandbox) trait Memory {
    /// Preflight the complete output before any allocation or cursor change.
    fn check(&mut self, ptr: u32, len: usize) -> Result<(), AbiFault>;
    /// Copy bytes from guest memory, rejecting out-of-bounds addresses.
    fn read(&mut self, pointer: u32, bytes: &mut [u8]) -> Result<(), AbiFault>;
    /// Native and filesystem packets carry the same little-endian words.
    /// The caller has already matched the argument count against its registry.
    fn arguments<const N: usize>(
        &mut self,
        pointer: u32,
        count: u32,
    ) -> Result<[u64; N], AbiFault> {
        let mut words = [[0; 8]; N];
        let input = words
            .get_mut(..count as usize)
            .ok_or(AbiFault::InvalidStatus("too many guest arguments"))?;
        self.read(pointer, input.as_flattened_mut())?;
        Ok(words.map(u64::from_le_bytes))
    }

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
        Self::bound(self.caller.data_mut())
    }

    fn bound(state: &mut StoreState) -> Result<&mut PlatformAbstractionLayer, AbiFault> {
        state.platform_mut().ok_or(AbiFault::InvalidStatus(
            "unbound store called a host import",
        ))
    }

    pub(in crate::wasm_sandbox) fn clock_ms(&self) -> u64 {
        self.caller.data().clock_ms()
    }
    pub(in crate::wasm_sandbox) fn advance_clock(&mut self, ms: u64) {
        self.caller.data_mut().advance_clock(ms);
    }
    pub(in crate::wasm_sandbox) fn memory_limit(&self) -> u64 {
        self.caller.data().memory_limit_bytes() as u64
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn defer_grace(&mut self, deferred: bool) {
        self.caller.data_mut().defer_grace(deferred);
    }

    fn exports(&self) -> Result<&MemoryExports, AbiFault> {
        self.caller
            .data()
            .memory_exports()
            .ok_or(AbiFault::InvalidMemory("guest has no exported memory"))
    }

    fn memory(&self) -> Result<wasmtime::Memory, AbiFault> {
        Ok(self.exports()?.linear)
    }

    /// A guest can grow memory on its next call. Keep the view inside this borrow.
    pub(in crate::wasm_sandbox) fn bytes(
        &self,
        pointer: u32,
        length: usize,
    ) -> Result<&[u8], AbiFault> {
        let data = self.memory()?.data(&self.caller);
        Ok(&data[region(pointer as usize, length, data.len())?])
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
        Ok((Self::bound(state)?, &mut data[span]))
    }
}

impl Memory for ImportContext<'_> {
    fn check(&mut self, ptr: u32, len: usize) -> Result<(), AbiFault> {
        region(ptr as usize, len, self.memory()?.data_size(&self.caller))?;
        Ok(())
    }

    fn read(&mut self, pointer: u32, bytes: &mut [u8]) -> Result<(), AbiFault> {
        bytes.copy_from_slice(self.bytes(pointer, bytes.len())?);
        Ok(())
    }

    fn write(&mut self, pointer: u32, bytes: &[u8]) -> Result<()> {
        let data = self.memory()?.data_mut(&mut self.caller);
        let target = region(pointer as usize, bytes.len(), data.len())?;
        data[target].copy_from_slice(bytes);
        Ok(())
    }

    fn allocate(&mut self, size_bytes: u32) -> Result<u32> {
        let pointer = match self.exports()?.allocate.clone() {
            Some(allocate) => allocate.call(&mut self.caller, size_bytes as i32)?,
            None => self
                .exports()?
                .fallback()?
                .call(&mut self.caller, (0, 0, 4, size_bytes as i32))?,
        } as u32;
        if pointer == 0 && size_bytes > 0 {
            return Err(AbiFault::Allocation(size_bytes as usize).into());
        }
        self.check(pointer, size_bytes as usize)?;
        Ok(pointer)
    }
    fn free(&mut self, pointer: u32, size_bytes: u32) -> Result<()> {
        match self.exports()?.free.clone() {
            Some(free) => free.call(&mut self.caller, pointer as i32)?,
            None => {
                self.exports()?
                    .fallback()?
                    .call(&mut self.caller, (pointer as i32, size_bytes as i32, 4, 0))?;
            }
        }
        Ok(())
    }
}
