use std::sync::Arc;

use anyhow::Context;

use isoplane_contracts::guest::imports::exports as guest_exports;

use crate::wasm_sandbox::image::state;
use crate::wasm_sandbox::image::{ImageBacking, ModuleHash, TemplateImage};
use crate::wasm_sandbox::{Result, WasmSandbox};

/// Compiler output is bound to its native engine and has no application
/// state. Mapping it for preparation or debugging requires the matching
/// admission from that engine.
#[derive(Clone)]
pub struct CompiledModule(TemplateImage);

impl CompiledModule {
    pub(in crate::wasm_sandbox) fn new(image: TemplateImage) -> Self {
        Self(image)
    }

    pub fn retain_storage(&mut self, owner: Arc<dyn Send + Sync>) {
        self.0.retain_storage(owner);
    }

    pub(in crate::wasm_sandbox) fn bind(
        self,
        engine: &WasmSandbox,
        admission: &crate::wasm_sandbox::AdmittedModule,
        purpose: crate::wasm_sandbox::ModulePurpose,
    ) -> Option<(TemplateImage, crate::wasm_sandbox::ModuleProfile)> {
        let profile = admission.authorizes(engine.admission(), self.0.identity(), purpose)?;
        if !self.0.is_raw_for(engine.stores()) {
            return None;
        }
        Some((self.0, profile.clone()))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn into_fixture(self) -> TemplateImage {
        self.0
    }
}

impl TemplateImage {
    pub(in crate::wasm_sandbox) fn serialize_module(&self) -> Result<Vec<u8>> {
        self.inner
            .module()
            .serialize()
            .map_err(anyhow::Error::from)
            .context("serializing compiled template")
    }

    pub(in crate::wasm_sandbox) fn inspect(
        runtime: &crate::wasm_sandbox::runtime::StoreRuntime,
        native: Arc<super::format::native::LinkedModule>,
        hash: ModuleHash,
        exports: &crate::wasm_sandbox::admission::CaptureExports,
    ) -> Result<TemplateImage> {
        // Instantiate once to read back the pre-initialised image: the
        // baseline the page diff runs against. Activation maps wasmtime's own
        // CoW image and never copies from this.
        let (mut store, inst) = runtime.probe(&native)?;
        let memory = inst
            .get_memory(&mut store, guest_exports::MEMORY)
            .with_context(|| format!("template does not export `{}`", guest_exports::MEMORY))?;
        let image = Arc::new(crate::wasm_sandbox::image::MemoryLayer::from_dense(
            memory.data(&store),
        ));
        let memory_pages = memory.size(&store) as u32;

        let mut mut_globals = Vec::with_capacity(exports.globals.len());
        for name in &exports.globals {
            let g = inst
                .get_global(&mut store, name)
                .with_context(|| format!("exported mutable global `{name}` vanished"))?;
            let v = g.get(&mut store);
            mut_globals.push(crate::wasm_sandbox::image::TemplateGlobal {
                name: name.clone(),
                value: state::GlobalValue::of(v, &store)?,
            });
        }

        let mut tables = Vec::with_capacity(exports.tables.len());
        let mut table_nullness = Vec::with_capacity(exports.tables.len());
        for name in &exports.tables {
            let t = inst
                .get_table(&mut store, name)
                .with_context(|| format!("exported table `{name}` vanished"))?;
            let size = t.size(&store);
            let mut nulls = Vec::with_capacity(size as usize);
            for i in 0..size {
                nulls.push(match t.get(&mut store, i) {
                    Some(wasmtime::Ref::Func(f)) => f.is_some(),
                    Some(wasmtime::Ref::Extern(e)) => e.is_some(),
                    Some(_) => true,
                    None => false,
                });
            }
            tables.push(crate::wasm_sandbox::image::TemplateTable {
                name: name.clone(),
                elements: size,
            });
            table_nullness.push(nulls);
        }

        let has_initialize = inst
            .get_func(&mut store, guest_exports::INITIALIZE)
            .is_some();
        drop(store);

        Ok(TemplateImage {
            hash,
            abi_rev: isoplane_contracts::guest::ABI_REV,
            inner: Arc::new(ImageBacking {
                origin: None,
                retained_storage: Vec::new(),
                #[cfg(target_os = "linux")]
                initialization_layer: None,
                activation_prefetch: None,
                filesystem: crate::wasm_sandbox::filesystem::GuestFileSystem::platform(
                    runtime.platform_files(),
                ),
                native,
                image,
                memory_pages,
                prepared_resources: Default::default(),
                mut_globals,
                tables,
                table_nullness,
                has_initialize,
                failed_storage: Default::default(),
                #[cfg(target_os = "linux")]
                layer_source: None,
            }),
        })
    }
}
