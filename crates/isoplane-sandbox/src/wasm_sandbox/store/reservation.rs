use anyhow::ensure;
#[cfg(target_os = "linux")]
use anyhow::Context;

use crate::wasm_sandbox::image::MapAccess;
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::WasmSandbox;
use crate::wasm_sandbox::{
    runtime::StoreRuntime, MappedState, PlatformServices, Result, TemplateImage,
};
use std::sync::Arc;

/// An unbound address space. Only a fresh platform can rebind it.
/// A checkpoint restore additionally reapplies the saved page delta.
pub struct ReservedMapping(MappedState);

impl ReservedMapping {
    /// Map a captured application before dispatch admission, without host resources.
    /// Returns `None` without Linux pooling or a captured template image.
    /// The retained activation consumes one slot from the engine's capacity.
    pub(in crate::wasm_sandbox) fn reserve(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> Result<Option<Box<ReservedMapping>>> {
        if !runtime.pooled() || !template.supports_reservation() {
            return Ok(None);
        }
        let mut instance = template.map(runtime, MapAccess::Reserved(memory_limit_bytes))?;
        #[cfg(target_os = "linux")]
        {
            let live = &mut instance.live;
            let ceiling_bytes = live.store.data().limits.ceiling_bytes;
            live.memory
                .prepare_growth(&mut live.store, ceiling_bytes)
                .map_err(anyhow::Error::from)
                .context("preparing guest memory growth before admission")?;
        }
        discard_pages(&mut instance)?;
        Ok(Some(Box::new(ReservedMapping(instance))))
    }
}

#[cfg(any(test, feature = "test-util"))]
pub(crate) fn evict(instance: MappedState) -> Option<Box<ReservedMapping>> {
    #[cfg(target_os = "linux")]
    let mut instance = instance;
    #[cfg(target_os = "linux")]
    if instance.runtime.pooled()
        && instance.template.supports_reservation()
        && instance.is_capture_eligible()
    {
        match discard_pages(&mut instance) {
            Ok(()) => return Some(Box::new(ReservedMapping(instance))),
            Err(error) => {
                tracing::warn!(%error, "page eviction failed; releasing saved instance mappings")
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    drop(instance);
    None
}

fn discard_pages(instance: &mut MappedState) -> Result<()> {
    let live = &mut instance.live;
    discard_linear_pages(live)?;
    live.store.data_mut().detach();
    Ok(())
}

fn discard_linear_pages(live: &mut crate::wasm_sandbox::store::LiveState) -> Result<()> {
    ensure!(
        live.store.data().wasm_depth == 0,
        "cannot evict an executing guest"
    );
    #[cfg(target_os = "linux")]
    {
        let length = live.memory.data_size(&live.store);
        if length != 0 {
            // SAFETY: exclusive ownership of the idle store excludes guest entry.
            // The full page-aligned range is owned by its private template mapping;
            // callers have saved the mutable state they keep.
            let result = unsafe {
                libc::madvise(
                    live.memory.data_ptr(&live.store).cast(),
                    length,
                    libc::MADV_DONTNEED,
                )
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error()).context("discarding guest pages");
            }
        }
    }
    Ok(())
}

impl ReservedMapping {
    pub fn memory_len(&self) -> usize {
        self.0.memory_len()
    }
    pub fn activate(
        mut self: Box<Self>,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Box<MappedState>> {
        let instance = &mut self.0;
        if instance.backing_failed() {
            return Err(crate::wasm_sandbox::BackingFault.into());
        }
        let bindings = instance.template.bind_platform(bindings)?;
        let live = &mut instance.live;
        let mut data = instance.runtime.bind(bindings);
        let retained = &live.store.data().limits;
        data.limits.ceiling_bytes = data.limits.ceiling_bytes.min(retained.ceiling_bytes);
        data.limits.memory_limit_bytes = data
            .limits
            .memory_limit_bytes
            .min(retained.memory_limit_bytes);
        ensure!(
            live.memory.data_size(&live.store) <= data.limits.memory_limit_bytes,
            "retained memory exceeds the instance's memory limit"
        );
        data.memory = Some(live.memory);
        *live.store.data_mut() = data;
        live.mutable
            .reset_globals(&mut live.store, &instance.template)?;
        instance.last = None;
        instance.last_violation = None;
        Ok(Box::new(self.0))
    }
}

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    pub fn map_activation(
        &self,
        template: &TemplateImage,
        limit: isoplane_contracts::config::GuestMemoryBytes,
    ) -> Result<Option<Box<ReservedMapping>>> {
        ReservedMapping::reserve(self.stores(), template, limit)
    }
}
