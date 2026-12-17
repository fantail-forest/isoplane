use anyhow::ensure;
#[cfg(target_os = "linux")]
use anyhow::Context;

use crate::wasm_sandbox::api::Bindings;
use crate::wasm_sandbox::store::context::StoreState;
use crate::wasm_sandbox::{
    PlatformServices, Result, StoreBackend, TemplateImage, UnsharedStore, WasmSandbox,
};

/// A retained address space. Activation restores bindings; a hibernated instance
/// also requires its saved delta before guest entry.
pub trait ReservedMapping: Send {
    fn memory_len(&self) -> usize;
    /// Rebind this address space without reinstantiating or replacing its mappings.
    fn activate(
        self: Box<Self>,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Box<dyn StoreBackend + Send>>;
}

struct Mapped(UnsharedStore);

impl WasmSandbox {
    /// Map a captured application before dispatch admission, without host resources.
    /// Returns `None` without Linux pooling or a captured template image.
    /// The retained activation consumes one slot from the engine's capacity.
    pub(in crate::wasm_sandbox) fn reserve_mapping(
        &self,
        template: &TemplateImage,
        memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> Result<Option<Box<dyn ReservedMapping>>> {
        if !self.inner.cfg.pooling || !supported(template) {
            return Ok(None);
        }
        let live = crate::wasm_sandbox::store::restore::instantiate(
            &self.inner,
            &template.inner,
            StoreState::unbound(&self.inner.cfg, memory_limit_bytes.get()),
        )?;
        #[cfg(target_os = "linux")]
        let mut live = live;
        #[cfg(target_os = "linux")]
        {
            let ceiling_bytes = live.store.data().limits.ceiling_bytes;
            live.memory
                .prepare_growth(&mut live.store, ceiling_bytes)
                .map_err(anyhow::Error::from)
                .context("preparing guest memory growth before admission")?;
        }
        let mut instance = UnsharedStore {
            engine: self.inner.clone(),
            template: template.inner.clone(),
            live,
            discarded: None,
            last: None,
            last_violation: None,
        };
        discard_pages(&mut instance)?;
        Ok(Some(Box::new(Mapped(instance))))
    }
}

fn supported(template: &TemplateImage) -> bool {
    #[cfg(target_os = "linux")]
    {
        template.inner.initialization_layer.is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = template;
        false
    }
}

#[cfg(any(test, feature = "test-util"))]
pub(crate) fn evict(instance: UnsharedStore) -> Option<Box<dyn ReservedMapping>> {
    #[cfg(target_os = "linux")]
    let mut instance = instance;
    #[cfg(target_os = "linux")]
    if instance.engine.cfg.pooling
        && instance.template.initialization_layer.is_some()
        && instance.is_capture_eligible()
    {
        match discard_pages(&mut instance) {
            Ok(()) => return Some(Box::new(Mapped(instance))),
            Err(error) => {
                tracing::warn!(%error, "page eviction failed; releasing saved instance mappings")
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    drop(instance);
    None
}

fn discard_pages(instance: &mut UnsharedStore) -> Result<()> {
    let live = &mut instance.live;
    discard_linear_pages(live)?;
    live.store.data_mut().bindings = None;
    live.store.data_mut().scratch = Vec::new();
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

impl ReservedMapping for Mapped {
    fn memory_len(&self) -> usize {
        self.0.memory_len()
    }
    fn activate(
        mut self: Box<Self>,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Box<dyn StoreBackend + Send>> {
        let instance = &mut self.0;
        if instance.template.storage_failed() {
            return Err(crate::wasm_sandbox::BackingFault.into());
        }
        let mut bindings = Bindings::Runtime(bindings);
        bindings.restore_prepared_resources(&instance.template.prepared_resources)?;
        let live = &mut instance.live;
        let mut data = StoreState::with_bindings(bindings, &instance.engine.cfg);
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
        data.platform_files = instance.template.filesystem_files.clone();
        *live.store.data_mut() = data;
        crate::wasm_sandbox::store::restore::restore_globals(
            &mut live.store,
            &live.globals,
            &instance.template,
        )?;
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
    ) -> Result<Option<Box<dyn ReservedMapping>>> {
        self.reserve_mapping(template, limit)
    }
}
