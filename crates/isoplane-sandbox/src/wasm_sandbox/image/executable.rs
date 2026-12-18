use std::sync::Arc;

use anyhow::Context;

use isoplane_contracts::guest::imports::exports as guest_exports;

use crate::wasm_sandbox::image::state;
use crate::wasm_sandbox::image::{ImageBacking, ModuleHash, TemplateImage};
use crate::wasm_sandbox::{Result, WasmSandbox};

/// A template's compiled artifact, as [`WasmSandbox::precompile`] produces it.
pub struct PrecompiledTemplate {
    /// The encoded metadata sidecar that identifies and vouches for `cwasm`.
    pub meta: Vec<u8>,
    /// The serialized native module, bare so that it can be mapped from byte 0.
    pub cwasm: Vec<u8>,
}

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
        let profile = admission.authorizes(engine, &self.0, purpose)?;
        Some((self.0, profile.clone()))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn into_fixture(self) -> TemplateImage {
        self.0
    }
}

impl TemplateImage {
    pub(in crate::wasm_sandbox) fn encode_compiled(
        &self,
        fingerprint: &str,
    ) -> Result<PrecompiledTemplate> {
        let cwasm = self
            .inner
            .module()
            .serialize()
            .map_err(anyhow::Error::from)
            .context("serializing compiled template")?;
        let meta = crate::wasm_sandbox::image::ArtifactMeta {
            magic: crate::wasm_sandbox::image::ARTIFACT_MAGIC,
            format: crate::wasm_sandbox::image::ARTIFACT_FORMAT,
            abi_rev: self.abi_rev,
            module_hash: self.hash.0,
            engine_fingerprint: fingerprint.to_owned(),
            cwasm_hash: *blake3::hash(&cwasm).as_bytes(),
            mut_global_names: self
                .inner
                .mut_globals
                .iter()
                .map(|global| global.name.clone())
                .collect(),
            table_names: self
                .inner
                .tables
                .iter()
                .map(|table| table.name.clone())
                .collect(),
        };
        let meta = postcard::to_allocvec(&meta).context("encoding artifact metadata")?;
        Ok(PrecompiledTemplate { meta, cwasm })
    }

    pub(in crate::wasm_sandbox) fn inspect(
        sandbox: &WasmSandbox,
        module: wasmtime::Module,
        hash: ModuleHash,
        mut_names: Vec<String>,
        table_names: Vec<String>,
    ) -> Result<TemplateImage> {
        // Instantiate once to read back the pre-initialised image: the
        // baseline the page diff runs against. Activation maps wasmtime's own
        // CoW image and never copies from this.
        let (mut store, inst) = sandbox.probe(&module)?;
        let memory = inst
            .get_memory(&mut store, guest_exports::MEMORY)
            .with_context(|| format!("template does not export `{}`", guest_exports::MEMORY))?;
        let image = Arc::new(crate::wasm_sandbox::image::MemoryLayer::from_dense(
            memory.data(&store),
        ));
        let memory_pages = memory.size(&store) as u32;

        let mut mut_globals = Vec::with_capacity(mut_names.len());
        for name in &mut_names {
            let g = inst
                .get_global(&mut store, name)
                .with_context(|| format!("exported mutable global `{name}` vanished"))?;
            let v = g.get(&mut store);
            mut_globals.push(crate::wasm_sandbox::image::TemplateGlobal {
                name: name.clone(),
                value: state::GlobalValue::of(v, &store)?,
            });
        }

        let mut tables = Vec::with_capacity(table_names.len());
        let mut table_nullness = Vec::with_capacity(table_names.len());
        for name in &table_names {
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
                    sandbox.platform_files(),
                ),
                native: Arc::new(crate::wasm_sandbox::image::format::native::SharedNative {
                    module,
                }),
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

/// Metadata checks run before native deserialization.
#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum NativeInputError {
    #[error("invalid native artifact metadata")]
    Corrupt,
    #[error("compiled cache entry does not match the requested portable input or engine profile")]
    Incompatible,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_metadata_rejects_an_obsolete_guest_abi() {
        let engine = WasmSandbox::new(crate::wasm_sandbox::SandboxProfile {
            pooling: false,
            ..Default::default()
        })
        .unwrap();
        let wasm = wat::parse_str("(module (memory (export \"memory\") 1))").unwrap();
        let compiled = engine.precompile(&wasm).unwrap();
        let hash = ModuleHash::of(&wasm);
        engine.check_native_input(&compiled.meta, hash).unwrap();
        let mut metadata: crate::wasm_sandbox::image::ArtifactMeta =
            postcard::from_bytes(&compiled.meta).unwrap();
        metadata.abi_rev = isoplane_contracts::guest::ABI_REV - 1;
        let previous = postcard::to_allocvec(&metadata).unwrap();
        assert_eq!(
            engine.check_native_input(&previous, hash),
            Err(NativeInputError::Incompatible)
        );
    }
}
