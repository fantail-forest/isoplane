use std::sync::Arc;

use anyhow::Context;
use wasmtime::{CallHook, Store, UpdateDeadline};

use crate::wasm_sandbox::image::{ImageBacking, TemplateGlobal, TemplateTable};
use crate::wasm_sandbox::store::context::{Kill, StoreState, WallCapExceeded};
use crate::wasm_sandbox::store::LiveState;
use crate::wasm_sandbox::{Result, SandboxRuntime, TemplateImage, UnsharedStore, WasmSandbox};
use {
    crate::wasm_sandbox::api::InitializationBindings, crate::wasm_sandbox::api::PlatformServices,
    crate::wasm_sandbox::platform::PlatformAbstractionLayer,
};

impl WasmSandbox {
    /// Map the template copy-on-write and bind `b` as this instance's import
    /// vtable.
    pub(in crate::wasm_sandbox) fn open_private(
        &self,
        t: &TemplateImage,
        b: Box<dyn PlatformServices>,
    ) -> Result<UnsharedStore> {
        if t.inner.storage_failed() {
            return Err(crate::wasm_sandbox::BackingFault.into());
        }
        self.activate_with(
            t,
            PlatformAbstractionLayer::runtime(b, t.inner.filesystem_files.clone()),
        )
    }

    /// Activate for restricted preparation without host resource authority.
    pub(in crate::wasm_sandbox) fn open_initializer(
        &self,
        t: &TemplateImage,
        b: Box<dyn InitializationBindings>,
    ) -> Result<UnsharedStore> {
        self.activate_with(
            t,
            PlatformAbstractionLayer::initializing(b, t.inner.filesystem_files.clone()),
        )
    }

    fn activate_with(
        &self,
        t: &TemplateImage,
        mut bindings: PlatformAbstractionLayer,
    ) -> Result<UnsharedStore> {
        bindings.restore_prepared_resources(&t.inner.prepared_resources)?;
        let data = StoreState::with_platform(bindings, &self.inner.cfg);
        let live = instantiate(&self.inner, &t.inner, data)?;
        Ok(UnsharedStore {
            engine: self.inner.clone(),
            template: t.inner.clone(),
            live,
            discarded: None,
            last: None,
            last_violation: None,
        })
    }
}

/// The shared activation path: a `Store`, the hooks, an instantiation, and
/// the export resolution the hot path needs.
pub(crate) fn instantiate(
    engine: &Arc<SandboxRuntime>,
    t: &Arc<ImageBacking>,
    data: StoreState,
) -> Result<LiveState> {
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
        tracing::info_span!("activation_store").in_scope(|| Store::new(&engine.wasmtime, data));
    store.limiter(|d| &mut d.limits);

    // The depth behind `is_parked` comes from wasmtime's own transition hook,
    // so it reflects the engine's view of the native stack rather than this
    // crate's bookkeeping around a call.
    store.call_hook(|mut ctx, hook| {
        let d = ctx.data_mut();
        match hook {
            CallHook::CallingWasm => d.wasm_depth += 1,
            CallHook::ReturningFromWasm => d.wasm_depth -= 1,
            _ => {}
        }
        Ok(())
    });

    // Epochs request a best-effort check; the monotonic meter determines usage.
    store.epoch_deadline_callback(|mut ctx| {
        let m = ctx.data().meter;
        ctx.data_mut()
            .check_occupancy(crate::wasm_sandbox::entry::clock::occupancy_nanos()?)?;

        if let Some(w) = m.wall0 {
            let wall = w.elapsed().as_nanos() as u64;
            if wall >= m.slice_wall_cap_ns {
                ctx.data_mut().kill.get_or_insert(Kill::Wall);
                return Err(WallCapExceeded { wall_ns: wall }.into());
            }
        }
        Ok(UpdateDeadline::Continue(m.check_ticks))
    });

    // With epoch interruption on, a store starts with an expired deadline.
    store.set_epoch_deadline(u64::MAX / 2);

    let inst = tracing::info_span!("activation_instantiate").in_scope(|| {
        engine
            .linker
            .instantiate(&mut store, t.module())
            .map_err(anyhow::Error::from)
            .context("activating template")
    })?;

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
    let table_baseline = tracing::info_span!("activation_table_baseline").in_scope(|| {
        crate::wasm_sandbox::image::capture::mutable::TableBaseline::capture(&mut store, &tables)
    })?;
    store.data_mut().memory = Some(memory);
    activation.record("linear_memory_bytes", memory.data_size(&store));

    Ok(LiveState {
        #[cfg(target_os = "linux")]
        storage,
        store,
        memory,
        exports,
        globals,
        tables,
        table_baseline,
    })
}

/// Refuses a template whose memory is already larger than the instance's
/// memory limit. The ceiling above the limit is room for dispatches to finish
/// in, not for the template, so no instance of it could start.
fn within_memory_limit(bytes: u64, store: &Store<StoreState>) -> Result<()> {
    let limit = store.data().limits.memory_limit_bytes as u64;
    anyhow::ensure!(
        bytes <= limit,
        "initialization left {} MiB in memory, more than the application's memory limit of {} MiB",
        bytes >> 20,
        limit >> 20
    );
    Ok(())
}

pub(crate) fn restore_globals(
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
    ) -> Result<UnsharedStore> {
        self.open_private(template, bindings)
    }
    pub fn activate_initialization(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> Result<UnsharedStore> {
        self.open_initializer(template, bindings)
    }
}
