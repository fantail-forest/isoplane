//! Compile or reopen native code against the sandbox that admitted it.
//! Cache selection, metadata and the compiler all use this exact input.
mod workers;
use super::{StoreRuntime, WasmSandbox};
use crate::wasm_sandbox::image::format::native::NativeIndex;
use crate::wasm_sandbox::{
    admission::CaptureExports, AdmittedModule, ModuleHash, ModulePurpose, PreparedError, Result,
    TemplateImage,
};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, sync::Arc};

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
        admission: &AdmittedModule,
        purpose: ModulePurpose,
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
/// Version of the sidecar encoding included in each compilation cache key.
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
    runtime: &'a StoreRuntime,
    natives: &'a NativeIndex,
    fingerprint: &'a str,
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
            runtime: self.stores(),
            natives: self.native_images(),
            fingerprint: self.compiler_fingerprint(),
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
            runtime: self.stores(),
            natives: self.native_images(),
            fingerprint: self.compiler_fingerprint(),
            wasm,
            digest: ModuleHash::of(wasm),
            exports: Cow::Owned(exports),
        })
    }

    pub fn compile_fixture(&self, wasm: &[u8]) -> Result<CompiledModule> {
        self.load_template(wasm).map(CompiledModule)
    }

    pub fn load_template(&self, wasm: &[u8]) -> Result<TemplateImage> {
        self.fixture_compilation(wasm)?.compile_native()
    }

    pub fn precompile(&self, wasm: &[u8]) -> Result<PrecompiledTemplate> {
        Ok(self.fixture_compilation(wasm)?.precompile()?)
    }
}

impl CompilerInput<'_> {
    /// Identity of the exact portable bytes the compiler will consume.
    pub fn digest(&self) -> ModuleHash {
        self.digest
    }

    /// Engine compatibility key for the native representation.
    pub fn fingerprint(&self) -> &str {
        self.fingerprint
    }

    fn compile_native(&self) -> Result<TemplateImage> {
        let module = self
            .compile_module()
            .map_err(anyhow::Error::from)
            .context("compiling template module")?;
        self.inspect(module)
    }

    pub(in crate::wasm_sandbox) fn inspect(
        &self,
        module: wasmtime::Module,
    ) -> Result<TemplateImage> {
        let native = self.natives.link(&module)?;
        TemplateImage::inspect(self.runtime, native, self.digest, &self.exports)
    }

    /// Keep metadata separate so the native module starts at file offset zero.
    pub fn precompile(&self) -> Result<PrecompiledTemplate, PreparedError> {
        let template = self.compile_native().map_err(PreparedError::Engine)?;
        let cwasm = template.serialize_module().map_err(PreparedError::Engine)?;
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
        let meta = postcard::to_allocvec(&meta)?;
        Ok(PrecompiledTemplate { meta, cwasm })
    }

    /// Decode the sidecar before starting any missing compilation. The
    /// result can load code only for this input and this engine.
    pub fn check_native_input(&self, bytes: &[u8]) -> Result<NativeArtifact<'_>, NativeInputError> {
        let meta: ArtifactMeta = postcard::from_bytes(bytes)
            .context("decoding artifact metadata")
            .map_err(NativeInputError::Corrupt)?;
        if meta.magic != ARTIFACT_MAGIC {
            return Err(NativeInputError::Corrupt(anyhow::anyhow!(
                "not an Isoplane template artifact"
            )));
        }
        self.require_compatible(&meta)
            .map_err(NativeInputError::Incompatible)?;
        Ok(NativeArtifact {
            input: self,
            cwasm_hash: meta.cwasm_hash,
        })
    }

    fn require_compatible(&self, meta: &ArtifactMeta) -> Result<()> {
        if meta.format != ARTIFACT_FORMAT {
            bail!(
                "template artifact format {} is not {}",
                meta.format,
                ARTIFACT_FORMAT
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
        if meta.module_hash != self.digest.0
            || meta.mut_global_names != self.exports.globals
            || meta.table_names != self.exports.tables
        {
            bail!("template artifact does not match the admitted compiler input");
        }
        Ok(())
    }
}

/// A checked compiler sidecar tied to one admitted input. The cache
/// owns its paths, while only the issuing sandbox can map the code.
pub struct NativeArtifact<'a> {
    input: &'a CompilerInput<'a>,
    cwasm_hash: [u8; 32],
}

impl NativeArtifact<'_> {
    /// Map compiled code and its memory image from the page cache.
    ///
    /// Stream the digest check and map the same open file without retaining
    /// a second copy of the module in memory.
    ///
    /// # Safety
    /// The checked metadata must come from a trusted run of
    /// [`CompilerInput::precompile`]. The file must remain immutable for the
    /// entire lifetime of the module and its instances.
    pub unsafe fn deserialize_file(
        &self,
        cwasm_path: &std::path::Path,
    ) -> Result<CompiledModule, NativeInputError> {
        let file = native_file(cwasm_path)
            .with_context(|| format!("opening {}", cwasm_path.display()))
            .map_err(NativeInputError::Io)?;
        let hash = blake3::Hasher::new()
            .update_reader(&file)
            .with_context(|| format!("reading {}", cwasm_path.display()))
            .map_err(NativeInputError::Io)?
            .finalize();
        if *hash.as_bytes() != self.cwasm_hash {
            return Err(NativeInputError::Corrupt(anyhow::anyhow!(
                "{} does not match the hash in its metadata; the artifact was tampered with or \
                 truncated and will not be mapped",
                cwasm_path.display()
            )));
        }
        // SAFETY: the caller vouches for the metadata and immutability.
        // Map the very file we checked, using the full file from offset zero.
        let module =
            unsafe { wasmtime::Module::deserialize_open_file(&self.input.runtime.engine, file) }
                .map_err(anyhow::Error::from)
                .with_context(|| format!("mapping precompiled template {}", cwasm_path.display()))
                .map_err(NativeInputError::engine)?;
        self.input
            .inspect(module)
            .map(CompiledModule)
            .map_err(NativeInputError::engine)
    }
}

// Wasmtime maps the whole file and retains it for the lifetime of the module.
// On Windows the file needs the same access and sharing as the engine's path loader.
fn native_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ,
        };
        options
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE)
            .share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

/// A failed lookup never supplies code to the caller. Only a storage
/// failure can be retried without correcting the entry or the request.
#[derive(Debug, thiserror::Error)]
pub enum NativeInputError {
    /// The sidecar or its associated native code could not be verified.
    #[error(transparent)]
    Corrupt(anyhow::Error),
    /// The artifact belongs to another input, profile, format or guest ABI.
    #[error(transparent)]
    Incompatible(anyhow::Error),
    /// The file could not be opened, read or mapped due to a storage error.
    #[error(transparent)]
    Io(anyhow::Error),
}

impl NativeInputError {
    // Wasmtime reports both I/O and invalid module data through its own error chain.
    fn engine(error: anyhow::Error) -> Self {
        if error.chain().any(|cause| cause.is::<std::io::Error>()) {
            Self::Io(error)
        } else {
            Self::Corrupt(error)
        }
    }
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
        assert!(matches!(
            input.check_native_input(&previous),
            Err(NativeInputError::Incompatible(_))
        ));
    }
}
