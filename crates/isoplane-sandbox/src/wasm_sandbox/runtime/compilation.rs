//! Compile or reopen native code against the sandbox that will inspect it.
use super::WasmSandbox;
use crate::wasm_sandbox::{
    CompiledModule, ModuleHash, NativeInputError, PrecompiledTemplate, Result, TemplateImage,
};
use anyhow::{bail, Context};

impl WasmSandbox {
    #[cfg(any(test, feature = "test-util"))]
    pub fn compile_fixture(&self, wasm: &[u8]) -> Result<CompiledModule> {
        self.compile_native(wasm).map(CompiledModule::new)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn load_template(&self, wasm: &[u8]) -> Result<TemplateImage> {
        self.compile_native(wasm)
    }

    /// Compiles portable WASM locally after checking its structural declarations.
    /// Compilation runs in the host process; this does not provide process isolation.
    pub(in crate::wasm_sandbox) fn compile_native(
        &self,
        template_wasm: &[u8],
    ) -> Result<TemplateImage> {
        crate::wasm_sandbox::image::structural_check(template_wasm)?;
        let module = crate::wasm_sandbox::admission::compiler::compile(
            self.linker.engine(),
            template_wasm,
            self.stores.profile.compiler_stack_bytes,
        )
        .map_err(anyhow::Error::from)
        .context("compiling template module")?;
        let mut_names = crate::wasm_sandbox::image::exported_mutable_globals(template_wasm)?;
        let table_names = crate::wasm_sandbox::image::exported_tables(template_wasm)?;
        TemplateImage::inspect(
            self,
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
        t.encode_compiled(self.compiler_fingerprint())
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
            unsafe { wasmtime::Module::deserialize_file(self.linker.engine(), cwasm_path) }
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!("mapping precompiled template {}", cwasm_path.display())
                })?;
        TemplateImage::inspect(
            self,
            module,
            ModuleHash(meta.module_hash),
            meta.mut_global_names,
            meta.table_names,
        )
        .map(CompiledModule::new)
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
        if meta.engine_fingerprint != self.fingerprint {
            bail!(
                "template artifact was built by engine {} but this engine is {}. Artifacts are \
                 keyed by module hash and engine fingerprint",
                meta.engine_fingerprint,
                self.fingerprint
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
}
