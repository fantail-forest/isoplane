//! Verify the selected backing before allowing the store to bind its
//! environment. All mappings share the same memory and globals restoration.
use super::{BackingFault, ImageBacking, TemplateGlobal, TemplateImage, TemplateTable};
use crate::wasm_sandbox::{
    api::ActivationError,
    filesystem::GuestFileSystem,
    runtime::StoreRuntime,
    store::{MappedMemory, StoreState},
};
use anyhow::{Context, Result};
use isoplane_contracts::guest::native_io::PreparedResources;
use wasmtime::Store;

mod state;
pub(in crate::wasm_sandbox) use state::MappedExports;

/// The mapping owns its backing and the instance that exported its memory.
/// Only the store binds callable exports, after restoration has succeeded.
pub(in crate::wasm_sandbox) struct MappedState {
    pages: MappedMemory,
    instance: wasmtime::Instance,
}

impl MappedState {
    pub(in crate::wasm_sandbox) fn into_parts(self) -> (MappedMemory, wasmtime::Instance) {
        (self.pages, self.instance)
    }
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
        runtime: &StoreRuntime,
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
        if self.inner.image.len() > data.memory_limit_bytes() {
            return Err(ActivationError::MemoryLimit);
        }
        let mapping = instantiate(self, data).map_err(ActivationError::classify)?;
        if mapping.pages.backing_failed() {
            return Err(ActivationError::StorageFault(BackingFault.into()));
        }
        Ok(mapping)
    }
}

/// All activations restore the same checked memory, globals and tables.
fn instantiate(template: &TemplateImage, data: StoreState) -> Result<MappedState> {
    let t = &template.inner;
    if t.storage_failed() {
        return Err(BackingFault.into());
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
    let memory = inst
        .get_memory(&mut store, isoplane_contracts::guest::exports::MEMORY)
        .context("module does not export memory")?;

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
    let layer = t.mapped_layer();
    #[cfg(not(target_os = "linux"))]
    let layer = t.image.is_layer().then_some(&t.image);

    if let Some(layer) = layer {
        let _restore = tracing::info_span!("activation_layer_restore").entered();
        let pages = memory.size(&store);
        if u64::from(t.memory_pages) > pages {
            memory.grow(&mut store, u64::from(t.memory_pages) - pages)?;
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: instantiation owns the idle Store, and the verified immutable image
            // matches the captured memory size. No guest entry occurs before all globals restore.
            unsafe { memory.restore_cow_image(&mut store, &layer.image) }?;
            let start = memory.data_ptr(&store) as usize;
            storage = Some(super::fault::Watch::new(
                start..start + memory.data_size(&store),
                super::fault::Access::ReadWrite,
            )?);
        }
        #[cfg(not(target_os = "linux"))]
        layer.write_to(memory.data_mut(&mut store));
        restore_globals(&mut store, &globals, t)?;
    }
    within_memory_limit(memory.data_size(&store) as u64, &store)?;
    drop(exports_stage);
    let state = tracing::info_span!("activation_table_baseline").in_scope(|| {
        MappedExports::bind(
            &mut store,
            globals,
            tables,
            #[cfg(target_os = "linux")]
            storage,
        )
    })?;
    activation.record("linear_memory_bytes", memory.data_size(&store));

    Ok(MappedState {
        pages: MappedMemory::new(state, store, memory, template.clone()),
        instance: inst,
    })
}

/// Refuses a template whose memory is already larger than the instance's
/// memory limit. The ceiling above the limit is room for dispatches to finish
/// in, not for the template, so no instance of it could start.
fn within_memory_limit(bytes: u64, store: &Store<StoreState>) -> Result<()> {
    if bytes > store.data().memory_limit_bytes() as u64 {
        return Err(ActivationError::MemoryLimit.into());
    }
    Ok(())
}

fn restore_globals(
    store: &mut Store<StoreState>,
    globals: &[wasmtime::Global],
    template: &ImageBacking,
) -> Result<()> {
    for (global, held) in globals.iter().zip(&template.mut_globals) {
        global.set(&mut *store, wasmtime::Val::from(held.value))?;
    }
    Ok(())
}
