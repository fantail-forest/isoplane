//! Resolve a verified image into one private Wasmtime store. Activation,
//! preparation and speculative mapping use the same backing and limits.
use super::{ImageBacking, MutableExports, TemplateGlobal, TemplateImage, TemplateTable};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::WasmSandbox;
use crate::wasm_sandbox::{
    api::{ActivationError, InitializationBindings, PlatformServices},
    platform::PlatformAbstractionLayer,
    runtime::StoreRuntime,
    store::{context::StoreState, MappedState},
    BackingFault, Result,
};
use anyhow::Context;
use isoplane_contracts::config::GuestMemoryBytes;
use std::sync::Arc;
use wasmtime::Store;

/// A reservation has no platform access until a serving scope binds it.
pub(in crate::wasm_sandbox) enum MapAccess {
    Reserved(GuestMemoryBytes),
    Initialization(Box<dyn InitializationBindings>),
    Serving(Box<dyn PlatformServices>),
    #[cfg(feature = "local-debug")]
    Debug(
        Box<dyn PlatformServices>,
        crate::wasm_sandbox::platform::DebugWait,
    ),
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

    pub(in crate::wasm_sandbox) fn map(
        &self,
        runtime: &Arc<StoreRuntime>,
        access: MapAccess,
    ) -> Result<MappedState> {
        self.check_engine(runtime)?;
        if self.storage_failed() {
            return Err(BackingFault.into());
        }
        let data = match access {
            MapAccess::Reserved(limit) => runtime.reserved(limit.get()),
            MapAccess::Initialization(bindings) => runtime.bind(
                PlatformAbstractionLayer::initializing(bindings, self.inner.filesystem.clone()),
            ),
            MapAccess::Serving(bindings) => runtime.bind(self.bind_platform(bindings)?),
            #[cfg(feature = "local-debug")]
            MapAccess::Debug(bindings, wait) => {
                // Debug state always starts from a raw module.
                if self.inner.prepared_resources != Default::default() {
                    return Err(ActivationError::Incompatible.into());
                }
                runtime.bind(PlatformAbstractionLayer::debugging(
                    bindings,
                    self.inner.filesystem.clone(),
                    wait,
                ))
            }
        };
        if self.inner.image.len() > data.limits.memory_limit_bytes {
            return Err(ActivationError::MemoryLimit.into());
        }
        let store = instantiate(runtime, self, data)?;
        if store.backing_failed() {
            return Err(BackingFault.into());
        }
        Ok(store)
    }

    /// A reservation and a direct mapping must receive the identical file
    /// namespace and prepared native handles before serving their first call.
    pub(in crate::wasm_sandbox) fn bind_platform(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<PlatformAbstractionLayer> {
        let mut platform =
            PlatformAbstractionLayer::runtime(bindings, self.inner.filesystem.clone());
        platform.restore_prepared_resources(&self.inner.prepared_resources)?;
        Ok(platform)
    }
}

/// The shared activation path: a `Store`, the hooks, an instantiation, and
/// the export resolution the hot path needs.
fn instantiate(
    runtime: &Arc<StoreRuntime>,
    template: &TemplateImage,
    data: StoreState,
) -> Result<MappedState> {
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
    let (memory, exports) =
        crate::wasm_sandbox::guest::GuestInterface::bind(inst, &mut store, t.has_initialize)?;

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

    Ok(MappedState::from_mapping(
        runtime.clone(),
        template.clone(),
        store,
        memory,
        exports,
        mutable,
        #[cfg(target_os = "linux")]
        storage,
    ))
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

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    pub fn open_fixture(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<MappedState> {
        template.map(self.stores(), MapAccess::Serving(bindings))
    }
    pub fn activate_initialization(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> Result<MappedState> {
        template.map(self.stores(), MapAccess::Initialization(bindings))
    }
}
