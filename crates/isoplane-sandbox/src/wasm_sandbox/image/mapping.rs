//! Verify the selected backing before allowing the store to bind its
//! environment. All mappings share the same memory and globals restoration.
use super::{ImageBacking, MutableExports, TemplateGlobal, TemplateImage, TemplateTable};
use crate::wasm_sandbox::{
    api::ActivationError, filesystem::GuestFileSystem, guest::GuestInterface,
    runtime::StoreRuntime, store::context::StoreState, BackingFault, Result,
};
use anyhow::Context;
use isoplane_contracts::guest::native_io::PreparedResources;
use std::sync::Arc;
use wasmtime::{Memory, Store};

mod live;
mod memory;

/// A fresh mapping transfers the guest's entry points and private memory
/// together. Verification discards the entry points without calling them.
pub(in crate::wasm_sandbox) struct MappedState {
    exports: GuestInterface,
    pages: MappedMemory,
}

impl MappedState {
    pub(in crate::wasm_sandbox) fn into_memory(self) -> MappedMemory {
        self.pages
    }

    pub(in crate::wasm_sandbox) fn pages(&self) -> &MappedMemory {
        &self.pages
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn pages_mut(&mut self) -> &mut MappedMemory {
        &mut self.pages
    }
}

/// The watch must go away before Wasmtime releases its address range.
/// The template in turn retains all backing until the store is gone.
pub(in crate::wasm_sandbox) struct MappedMemory {
    #[cfg(target_os = "linux")]
    storage: Option<super::fault::Watch>,
    store: Store<StoreState>,
    memory: Memory,
    mutable: MutableExports,
    template: TemplateImage,
}

/// The file namespace and portable resources from the same verified image.
/// No live host services or debug endpoint are part of a template.
pub(in crate::wasm_sandbox) struct ImageResources<'a> {
    pub(in crate::wasm_sandbox) files: &'a GuestFileSystem,
    pub(in crate::wasm_sandbox) prepared: &'a PreparedResources,
}

impl TemplateImage {
    pub(super) fn check_engine(
        &self,
        runtime: &StoreRuntime,
    ) -> std::result::Result<(), ActivationError> {
        if self.abi_revision() != isoplane_contracts::guest::ABI_REV
            || !runtime.owns_module(self.inner.module())
        {
            return Err(ActivationError::Incompatible);
        }
        Ok(())
    }

    pub(in crate::wasm_sandbox) fn resources(&self) -> ImageResources<'_> {
        ImageResources {
            files: &self.inner.filesystem,
            prepared: &self.inner.prepared_resources,
        }
    }

    /// Invoke the binding only after compatibility and backing checks. A
    /// failed mapping drops its private state before any guest can enter.
    pub(in crate::wasm_sandbox) fn map(
        &self,
        runtime: &Arc<StoreRuntime>,
        bind: impl FnOnce(
            &StoreRuntime,
            ImageResources<'_>,
        ) -> std::result::Result<StoreState, ActivationError>,
    ) -> std::result::Result<MappedState, ActivationError> {
        self.check_engine(runtime)?;
        if self.storage_failed() {
            return Err(ActivationError::StorageFault(BackingFault.into()));
        }
        let data = bind(runtime, self.resources())?;
        if self.inner.image.len() > data.limits.memory_limit_bytes {
            return Err(ActivationError::MemoryLimit);
        }
        let mapping = instantiate(self, data).map_err(ActivationError::classify)?;
        if mapping.pages.backing_failed() {
            return Err(ActivationError::StorageFault(BackingFault.into()));
        }
        Ok(mapping)
    }
}

/// The shared activation path: a `Store`, the hooks, an instantiation, and
/// the export resolution the hot path needs.
fn instantiate(template: &TemplateImage, data: StoreState) -> Result<MappedState> {
    let t = &template.inner;
    if t.storage_failed() {
        return Err(crate::wasm_sandbox::BackingFault.into());
    }
    let activation = tracing::info_span!(
        "activation",
        linear_memory_bytes = tracing::field::Empty,
        mutable_globals = t.mut_globals.len(),
        tables = t.tables.len(),
    );
    let _activation = activation.enter();
    let mut store =
        tracing::info_span!("activation_store").in_scope(|| data.attach(t.module().engine()));
    let inst = tracing::info_span!("activation_instantiate")
        .in_scope(|| t.native.instantiate(&mut store))
        .map_err(anyhow::Error::from)
        .context("activating template")?;

    let exports_stage = tracing::info_span!("activation_exports").entered();
    let (memory, exports) = GuestInterface::bind(inst, &mut store, t.has_initialize)?;

    let mut globals = Vec::with_capacity(t.mut_globals.len());
    for TemplateGlobal { name, .. } in &t.mut_globals {
        globals.push(
            inst.get_global(&mut store, name)
                .with_context(|| format!("exported mutable global `{name}` vanished"))?,
        );
    }
    let mut tables = Vec::with_capacity(t.tables.len());
    for TemplateTable { name, .. } in &t.tables {
        tables.push(
            inst.get_table(&mut store, name)
                .with_context(|| format!("exported table `{name}` vanished"))?,
        );
    }

    #[cfg(target_os = "linux")]
    let mut storage = None;
    #[cfg(target_os = "linux")]
    if let Some(layer) = &t.initialization_layer {
        let _restore = tracing::info_span!("activation_layer_restore").entered();
        let pages = memory.size(&store);
        if u64::from(t.memory_pages) > pages {
            memory.grow(&mut store, u64::from(t.memory_pages) - pages)?;
        }
        // SAFETY: instantiation owns the idle Store, and the verified immutable image
        // matches the captured memory size. No guest entry occurs before all globals restore.
        unsafe { memory.restore_cow_image(&mut store, layer) }?;
        let start = memory.data_ptr(&store) as usize;
        storage = Some(crate::wasm_sandbox::image::fault::Watch::new(
            start..start + memory.data_size(&store),
            crate::wasm_sandbox::image::fault::Access::ReadWrite,
        )?);
        restore_globals(&mut store, &globals, t)?;
    }
    // Without a copy-on-write mapping of the layer, activation copies it over
    // the memory the unchanged module instantiated with.
    #[cfg(not(target_os = "linux"))]
    if t.image.is_layer() {
        let _restore = tracing::info_span!("activation_layer_restore").entered();
        let pages = memory.size(&store);
        if u64::from(t.memory_pages) > pages {
            memory.grow(&mut store, u64::from(t.memory_pages) - pages)?;
        }
        t.image.write_to(memory.data_mut(&mut store));
        restore_globals(&mut store, &globals, t)?;
    }
    within_memory_limit(memory.data_size(&store) as u64, &store)?;
    drop(exports_stage);
    let mutable = tracing::info_span!("activation_table_baseline")
        .in_scope(|| MutableExports::bind(&mut store, globals, tables))?;
    store.data_mut().memory = Some(memory);
    activation.record("linear_memory_bytes", memory.data_size(&store));

    Ok(MappedState {
        exports,
        pages: MappedMemory {
            #[cfg(target_os = "linux")]
            storage,
            store,
            memory,
            mutable,
            template: template.clone(),
        },
    })
}

/// Refuses a template whose memory is already larger than the instance's
/// memory limit. The ceiling above the limit is room for dispatches to finish
/// in, not for the template, so no instance of it could start.
fn within_memory_limit(bytes: u64, store: &Store<StoreState>) -> Result<()> {
    if bytes > store.data().limits.memory_limit_bytes as u64 {
        return Err(ActivationError::MemoryLimit.into());
    }
    Ok(())
}

pub(super) fn restore_globals(
    store: &mut Store<StoreState>,
    globals: &[wasmtime::Global],
    template: &ImageBacking,
) -> Result<()> {
    for (global, held) in globals.iter().zip(&template.mut_globals) {
        global.set(&mut *store, wasmtime::Val::from(held.value))?;
    }
    Ok(())
}
