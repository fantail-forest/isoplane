//! Compile or reopen native code against the sandbox that admitted it.
//! Cache selection, metadata and the compiler all use this exact input.
use super::WasmSandbox;
use crate::wasm_sandbox::{
    admission::{compiler, CaptureExports},
    AdmittedModule, CompiledModule, ModuleHash, ModulePurpose, Result, TemplateImage,
};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// The executable loader checks this metadata before mapping compiled
/// code. It also supplies the names needed alongside the `.cwasm` file.
#[derive(Serialize, Deserialize)]
struct ArtifactMeta {
    magic: [u8; 8],
    format: u32,
    abi_rev: u32,
    module_hash: [u8; 32],
    engine_fingerprint: String,
    /// blake3 of the `.cwasm`, checked before the file is mapped.
    cwasm_hash: [u8; 32],
    mut_global_names: Vec<String>,
    table_names: Vec<String>,
}

const ARTIFACT_MAGIC: [u8; 8] = *b"ISOPTMPL";
pub const ARTIFACT_FORMAT: u32 = 7;

/// A template's compiled artifact, as [`CompilerInput::precompile`] produces it.
pub struct PrecompiledTemplate {
    /// The encoded metadata sidecar that identifies and vouches for `cwasm`.
    pub meta: Vec<u8>,
    /// The serialized native module, bare so that it can be mapped from byte 0.
    pub cwasm: Vec<u8>,
}

/// A short-lived view of the final portable module and its checked exports.
/// The cache can inspect the content key without accessing the byte buffer.
pub struct CompilerInput<'a> {
    sandbox: &'a WasmSandbox,
    wasm: &'a [u8],
    digest: ModuleHash,
    exports: Cow<'a, CaptureExports>,
}

impl WasmSandbox {
    /// Accept only the admission issued here for the requested stage.
    pub fn compilation<'a>(
        &'a self,
        admitted: &'a AdmittedModule,
        purpose: ModulePurpose,
    ) -> Option<CompilerInput<'a>> {
        let exports = admitted.exports_for(self.admission(), purpose)?;
        let (wasm, digest) = admitted.compiler_code();
        Some(CompilerInput {
            sandbox: self,
            wasm,
            digest,
            exports: Cow::Borrowed(exports),
        })
    }
}

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    /// Harness-only compilation of partial modules used to exercise ABI behavior.
    pub fn fixture_compilation<'a>(&'a self, wasm: &'a [u8]) -> Result<CompilerInput<'a>> {
        let exports = CaptureExports::fixture(wasm)?;
        Ok(CompilerInput {
            sandbox: self,
            wasm,
            digest: ModuleHash::of(wasm),
            exports: Cow::Owned(exports),
        })
    }

    pub fn compile_fixture(&self, wasm: &[u8]) -> Result<CompiledModule> {
        self.load_template(wasm).map(CompiledModule::new)
    }

    pub fn load_template(&self, wasm: &[u8]) -> Result<TemplateImage> {
        self.fixture_compilation(wasm)?.compile_native()
    }

    pub fn precompile(&self, wasm: &[u8]) -> Result<PrecompiledTemplate> {
        self.fixture_compilation(wasm)?.precompile()
    }
}

impl CompilerInput<'_> {
    pub fn digest(&self) -> ModuleHash {
        self.digest
    }

    pub fn fingerprint(&self) -> &str {
        self.sandbox.compiler_fingerprint()
    }

    fn compile_native(&self) -> Result<TemplateImage> {
        let module = compiler::compile(
            &self.sandbox.stores.engine,
            self.wasm,
            self.sandbox.stores.profile.compiler_stack_bytes,
        )
        .map_err(anyhow::Error::from)
        .context("compiling template module")?;
        self.inspect(module)
    }

    pub(in crate::wasm_sandbox) fn inspect(
        &self,
        module: wasmtime::Module,
    ) -> Result<TemplateImage> {
        let native = self.sandbox.native_images().link(&module)?;
        TemplateImage::inspect(self.sandbox.stores(), native, self.digest, &self.exports)
    }

    /// Keep metadata separate so the native module starts at file offset zero.
    pub fn precompile(&self) -> Result<PrecompiledTemplate> {
        let template = self.compile_native()?;
        let cwasm = template.serialize_module()?;
        let meta = ArtifactMeta {
            magic: ARTIFACT_MAGIC,
            format: ARTIFACT_FORMAT,
            abi_rev: template.abi_revision(),
            module_hash: self.digest.0,
            engine_fingerprint: self.fingerprint().to_owned(),
            cwasm_hash: *blake3::hash(&cwasm).as_bytes(),
            mut_global_names: self.exports.globals.clone(),
            table_names: self.exports.tables.clone(),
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
    /// by [`CompilerInput::precompile`]: a crafted metadata plus a matching
    /// `.cwasm` bypasses wasm validation and runs as native code. The file is
    /// mapped, not read, so nothing may rewrite it while the template is
    /// alive; a truncation under the mapping is a fault inside guest code, not
    /// an error return.
    pub unsafe fn deserialize_file(
        &self,
        meta: &[u8],
        cwasm_path: &std::path::Path,
    ) -> Result<CompiledModule> {
        let meta: ArtifactMeta =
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
            unsafe { wasmtime::Module::deserialize_file(&self.sandbox.stores.engine, cwasm_path) }
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!("mapping precompiled template {}", cwasm_path.display())
                })?;
        self.inspect(module).map(CompiledModule::new)
    }

    fn check_artifact_meta(&self, meta: &ArtifactMeta) -> Result<()> {
        if meta.magic != ARTIFACT_MAGIC {
            bail!("not an Isoplane template artifact");
        }
        if meta.format != ARTIFACT_FORMAT {
            bail!(
                "template artifact format {} is not {}",
                meta.format,
                ARTIFACT_FORMAT
            );
        }
        if meta.engine_fingerprint != self.sandbox.fingerprint {
            bail!(
                "template artifact was built by engine {} but this engine is {}. Artifacts are \
                 keyed by module hash and engine fingerprint",
                meta.engine_fingerprint,
                self.sandbox.fingerprint
            );
        }
        if meta.abi_rev != isoplane_contracts::guest::ABI_REV {
            bail!(
                "template artifact is ABI rev {} but this engine is rev {}",
                meta.abi_rev,
                isoplane_contracts::guest::ABI_REV
            );
        }
        if meta.module_hash != self.digest.0
            || meta.mut_global_names != self.exports.globals
            || meta.table_names != self.exports.tables
        {
            bail!("template artifact does not match the admitted compiler input");
        }
        Ok(())
    }

    /// Inspect compiler metadata without loading any native code. A corrupt
    /// entry must never be treated as a cache miss.
    pub fn check_native_input(&self, bytes: &[u8]) -> std::result::Result<(), NativeInputError> {
        let meta: ArtifactMeta =
            postcard::from_bytes(bytes).map_err(|_| NativeInputError::Corrupt)?;
        if meta.magic != ARTIFACT_MAGIC {
            return Err(NativeInputError::Corrupt);
        }
        if self.check_artifact_meta(&meta).is_err() {
            return Err(NativeInputError::Incompatible);
        }
        Ok(())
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
        let input = engine.fixture_compilation(&wasm).unwrap();
        let compiled = input.precompile().unwrap();
        input.check_native_input(&compiled.meta).unwrap();
        let mut metadata: ArtifactMeta = postcard::from_bytes(&compiled.meta).unwrap();
        metadata.abi_rev = isoplane_contracts::guest::ABI_REV - 1;
        let previous = postcard::to_allocvec(&metadata).unwrap();
        assert_eq!(
            input.check_native_input(&previous),
            Err(NativeInputError::Incompatible)
        );
    }
}
