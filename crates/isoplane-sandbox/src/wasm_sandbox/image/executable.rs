use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context};
use wasmtime::Store;

use isoplane_contracts::guest::imports::exports as guest_exports;

use crate::wasm_sandbox::api::{GuestImport, PlatformServices};
use crate::wasm_sandbox::image::state;
use crate::wasm_sandbox::image::{ImageBacking, ModuleHash, TemplateImage};
use crate::wasm_sandbox::store::context::StoreState;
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

impl WasmSandbox {
    #[cfg(any(test, feature = "test-util"))]
    pub fn compile_fixture(&self, wasm: &[u8]) -> Result<CompiledModule> {
        self.compile_native(wasm).map(CompiledModule)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn load_template(&self, wasm: &[u8]) -> Result<TemplateImage> {
        self.compile_native(wasm)
    }

    /// Compiles portable WASM locally after checking its structural declarations.
    /// Compilation runs in the host process; this does not provide process isolation.
    pub(super) fn compile_native(&self, template_wasm: &[u8]) -> Result<TemplateImage> {
        crate::wasm_sandbox::image::structural_check(template_wasm)?;
        let module = crate::wasm_sandbox::admission::compiler::compile(
            &self.inner.wasmtime,
            template_wasm,
            self.inner.cfg.compiler_stack_bytes,
        )
        .map_err(anyhow::Error::from)
        .context("compiling template module")?;
        let mut_names = crate::wasm_sandbox::image::exported_mutable_globals(template_wasm)?;
        let table_names = crate::wasm_sandbox::image::exported_tables(template_wasm)?;
        self.finish_template(
            module,
            ModuleHash::of(template_wasm),
            mut_names,
            table_names,
        )
    }

    /// Compile a template's wasm to the two artifact parts, the metadata
    /// sidecar and the bare `.cwasm`, under this engine's configuration.
    /// Compiling with a differently configured engine produces a `.cwasm` the
    /// load path refuses. Two files because `Module::deserialize_file` maps a
    /// path and needs the `.cwasm` to start at byte 0.
    pub fn precompile(&self, template_wasm: &[u8]) -> Result<PrecompiledTemplate> {
        let t = self.compile_native(template_wasm)?;
        let cwasm = t
            .inner
            .module()
            .serialize()
            .map_err(anyhow::Error::from)
            .context("serializing compiled template")?;
        let meta = crate::wasm_sandbox::image::ArtifactMeta {
            magic: crate::wasm_sandbox::image::ARTIFACT_MAGIC,
            format: crate::wasm_sandbox::image::ARTIFACT_FORMAT,
            abi_rev: t.abi_rev,
            module_hash: t.hash.0,
            engine_fingerprint: self.inner.fingerprint.clone(),
            cwasm_hash: *blake3::hash(&cwasm).as_bytes(),
            mut_global_names: t
                .inner
                .mut_globals
                .iter()
                .map(|global| global.name.clone())
                .collect(),
            table_names: t
                .inner
                .tables
                .iter()
                .map(|table| table.name.clone())
                .collect(),
        };
        let meta = postcard::to_allocvec(&meta).context("encoding artifact metadata")?;
        Ok(PrecompiledTemplate { meta, cwasm })
    }

    /// Load a template by mapping its compiled artifact, so the code and the
    /// memory image are page cache rather than a private copy per process.
    ///
    /// The `.cwasm` is checked against the hash in `meta` before anything is
    /// mapped, so a tampered or truncated file is refused with an error. What
    /// the check cannot cover is `meta` itself, hence the unsafety.
    ///
    /// # Safety
    /// `meta` must come from a source the caller trusts to have been written
    /// by [`WasmSandbox::precompile`]: a crafted metadata plus a matching
    /// `.cwasm` bypasses wasm validation and runs as native code. The file is
    /// mapped, not read, so nothing may rewrite it while the template is
    /// alive; a truncation under the mapping is a fault inside guest code, not
    /// an error return.
    pub unsafe fn deserialize_file(
        &self,
        meta: &[u8],
        cwasm_path: &std::path::Path,
    ) -> Result<CompiledModule> {
        let meta: crate::wasm_sandbox::image::ArtifactMeta =
            postcard::from_bytes(meta).context("decoding artifact metadata")?;
        self.check_artifact_meta(&meta)?;
        let cwasm = std::fs::read(cwasm_path)
            .with_context(|| format!("reading {}", cwasm_path.display()))?;
        if *blake3::hash(&cwasm).as_bytes() != meta.cwasm_hash {
            bail!(
                "{} does not match the hash in its metadata; the artifact was tampered with or \
                 truncated and will not be mapped",
                cwasm_path.display()
            );
        }
        drop(cwasm);
        // SAFETY: the file's contents were hashed against the metadata just
        // above, and the caller vouches for the metadata (see the doc comment).
        let module =
            unsafe { wasmtime::Module::deserialize_file(&self.inner.wasmtime, cwasm_path) }
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!("mapping precompiled template {}", cwasm_path.display())
                })?;
        self.finish_template(
            module,
            ModuleHash(meta.module_hash),
            meta.mut_global_names,
            meta.table_names,
        )
        .map(CompiledModule)
    }

    fn check_artifact_meta(&self, meta: &crate::wasm_sandbox::image::ArtifactMeta) -> Result<()> {
        if meta.magic != crate::wasm_sandbox::image::ARTIFACT_MAGIC {
            bail!("not an Isoplane template artifact");
        }
        if meta.format != crate::wasm_sandbox::image::ARTIFACT_FORMAT {
            bail!(
                "template artifact format {} is not {}",
                meta.format,
                crate::wasm_sandbox::image::ARTIFACT_FORMAT
            );
        }
        if meta.engine_fingerprint != self.inner.fingerprint {
            bail!(
                "template artifact was built by engine {} but this engine is {}. Artifacts are \
                 keyed by module hash and engine fingerprint",
                meta.engine_fingerprint,
                self.inner.fingerprint
            );
        }
        if meta.abi_rev != isoplane_contracts::guest::ABI_REV {
            bail!(
                "template artifact is ABI rev {} but this engine is rev {}",
                meta.abi_rev,
                isoplane_contracts::guest::ABI_REV
            );
        }
        Ok(())
    }

    /// Compatibility tuple for native artifacts produced by this sandbox.
    pub fn compiler_fingerprint(&self) -> &str {
        &self.inner.fingerprint
    }

    /// Inspect compiler metadata without loading any native code. A corrupt
    /// entry must never be treated as a cache miss.
    pub fn check_native_input(
        &self,
        bytes: &[u8],
        expected: ModuleHash,
    ) -> std::result::Result<(), NativeInputError> {
        let meta: crate::wasm_sandbox::image::ArtifactMeta =
            postcard::from_bytes(bytes).map_err(|_| NativeInputError::Corrupt)?;
        if meta.magic != crate::wasm_sandbox::image::ARTIFACT_MAGIC {
            return Err(NativeInputError::Corrupt);
        }
        if meta.module_hash != expected.0 || self.check_artifact_meta(&meta).is_err() {
            return Err(NativeInputError::Incompatible);
        }
        Ok(())
    }

    pub(crate) fn finish_template(
        &self,
        module: wasmtime::Module,
        hash: ModuleHash,
        mut_names: Vec<String>,
        table_names: Vec<String>,
    ) -> Result<TemplateImage> {
        // Instantiate once to read back the pre-initialised image: the
        // baseline the page diff runs against. Activation maps wasmtime's own
        // CoW image and never copies from this.
        let called_import = Arc::new(AtomicBool::new(false));
        let mut probe_state = StoreState::new(
            Box::new(DenyAll {
                called: called_import.clone(),
            }),
            &self.inner.cfg,
        );
        probe_state.clock_ms = 0;
        let mut store = Store::new(&self.inner.wasmtime, probe_state);
        store.limiter(|d| &mut d.limits);
        store.set_epoch_deadline(u64::MAX / 2);

        let inst = self
            .inner
            .linker
            .instantiate(&mut store, &module)
            .map_err(anyhow::Error::from)
            .context("instantiating the template to read its pre-initialized image")?;
        if called_import.load(Ordering::Relaxed) {
            bail!(
                "template instantiation called a host import; a template whose start function \
                 reaches the host would bake one host response into every instance"
            );
        }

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
                manifest: None,
                retained_storage: Vec::new(),
                #[cfg(target_os = "linux")]
                initialization_layer: None,
                activation_prefetch: None,
                filesystem: crate::wasm_sandbox::filesystem::GuestFileSystem::platform(
                    &self.inner.cfg.platform_files,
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

/// Bindings for the probe instantiation in `finish_template`. Records that
/// an import was called so the template can be refused; reading the image
/// must have no side effects.
struct DenyAll {
    called: Arc<AtomicBool>,
}

impl PlatformServices for DenyAll {
    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn call_future(&mut self, _call: GuestImport<'_>) -> u64 {
        self.called.store(true, Ordering::Relaxed);
        0
    }
    fn call_sync(&mut self, _call: GuestImport<'_>) -> i64 {
        self.called.store(true, Ordering::Relaxed);
        0
    }
    fn slice_clock_ms(&self) -> u64 {
        0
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
