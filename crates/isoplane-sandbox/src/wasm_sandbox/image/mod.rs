//! Immutable template state, native code and verified image mappings.
pub mod capture;
// Standalone checkpoint exercises never run during serving or reclamation.
#[cfg(any(test, feature = "test-util"))]
pub mod checkpoint;
pub(crate) mod executable;
#[cfg(target_os = "linux")]
pub(crate) mod fault;
pub mod format;
mod mapping;
pub(super) use capture::mutable::MutableExports;
pub(super) use mapping::MapAccess;
mod memory;
#[cfg(target_os = "linux")]
pub(crate) mod pages;
pub mod runtime;
pub mod state;

pub use memory::MemoryLayer;
#[cfg(any(test, feature = "test-util"))]
pub use memory::IMAGE_PAGE_BYTES;
use std::sync::Arc;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use wasmtime::Module;

use crate::wasm_sandbox::image::state::GlobalValue;

/// An exported mutable global and the value its template holds.
#[derive(Clone, Serialize, Deserialize)]
pub struct TemplateGlobal {
    /// The global's export name.
    pub name: String,
    /// The value an instance of the template starts with.
    pub value: GlobalValue,
}

/// An exported table and its size once the template is instantiated.
#[derive(Clone, Serialize, Deserialize)]
pub struct TemplateTable {
    /// The table's export name.
    pub name: String,
    /// The number of elements the instantiated table holds.
    pub elements: u64,
}

/// Identity of a module and its immutable application content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleHash(pub [u8; 32]);

impl ModuleHash {
    pub fn of(bytes: &[u8]) -> Self {
        ModuleHash(*blake3::hash(bytes).as_bytes())
    }
    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// A compiled, pre-initialised module ready to be mapped into slots. Clones
/// share one compiled module and memory image.
#[derive(Clone)]
pub struct TemplateImage {
    hash: ModuleHash,
    /// A hibernation delta is valid only against its own module hash and ABI
    /// rev.
    abi_rev: u32,
    inner: Arc<ImageBacking>,
}

/// An image verified against its manifest and all referenced payloads.
/// The format reader issues this only after checking the target profile,
/// native module, state and any required baseline. Providers can pin their
/// own backing files, but cannot change the guest or its identity.
#[derive(Clone)]
pub struct RestoredImage {
    template: TemplateImage,
    identity: format::PreparedIdentity,
}

impl RestoredImage {
    pub fn prepared_identity(&self) -> format::PreparedIdentity {
        self.identity
    }

    pub fn identity(&self) -> ModuleHash {
        self.template.identity()
    }

    pub fn has_initialize(&self) -> bool {
        self.template.has_initialize()
    }

    pub fn storage_failed(&self) -> bool {
        self.template.storage_failed()
    }

    pub fn retain_storage(&mut self, storage: Arc<dyn Send + Sync>) {
        self.template.retain_storage(storage);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fixture(&self) -> &TemplateImage {
        &self.template
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn into_fixture(self) -> TemplateImage {
        self.template
    }
}

/// Backing keeps the exact origin even when binding application files
/// gives the initializing store its own content hash.
#[derive(Clone, Copy, PartialEq, Eq)]
struct VerifiedOrigin {
    module: ModuleHash,
    sha256: [u8; 32],
}

struct ImageBacking {
    /// Issued only when a prepared manifest has actually been verified.
    origin: Option<VerifiedOrigin>,
    #[cfg(target_os = "linux")]
    initialization_layer: Option<wasmtime::CowMemoryImage>,
    activation_prefetch: Option<Arc<crate::wasm_sandbox::image::format::prefetch::Payloads>>,
    filesystem: crate::wasm_sandbox::filesystem::GuestFileSystem,
    /// The compiled module. Prepared templates with the same native payload
    /// share one, and holding it keeps its engine's index entry alive.
    native: Arc<crate::wasm_sandbox::image::format::native::SharedNative>,
    /// Restored stores share this post-initialization memory image.
    image: Arc<crate::wasm_sandbox::image::MemoryLayer>,
    memory_pages: u32,
    prepared_resources: isoplane_contracts::guest::native_io::PreparedResources,
    /// Exported mutable globals in module index order, with their template
    /// values, so capture and restore agree on an ordering without names in
    /// the delta.
    mut_globals: Vec<TemplateGlobal>,
    /// Exported tables, in export order, with their instantiated sizes.
    tables: Vec<TemplateTable>,
    /// Per exported table, whether each slot held a non-null reference, so
    /// capture can detect a table mutation.
    table_nullness: Vec<Vec<bool>>,
    has_initialize: bool,
    /// Set when an instance's call read this template's mapped storage after it failed.
    failed_storage: std::sync::atomic::AtomicBool,
    /// The mapped baseline file a layer over this template maps its
    /// unchanged pages from.
    #[cfg(target_os = "linux")]
    layer_source: Option<wasmtime::CowMemorySource>,
    // Release storage leases after the mappings that depend on them.
    retained_storage: Vec<Arc<dyn Send + Sync>>,
}

impl ImageBacking {
    fn module(&self) -> &Module {
        &self.native.module
    }

    fn storage_failed(&self) -> bool {
        self.failed_storage
            .load(std::sync::atomic::Ordering::Acquire)
            || self.image.storage_failed()
    }

    /// A copy that shares this template's code, memory and mapped storage.
    fn share(&self) -> Self {
        Self {
            origin: self.origin,
            retained_storage: self.retained_storage.clone(),
            #[cfg(target_os = "linux")]
            initialization_layer: self.initialization_layer.clone(),
            activation_prefetch: self.activation_prefetch.clone(),
            filesystem: self.filesystem.clone(),
            native: Arc::clone(&self.native),
            image: Arc::clone(&self.image),
            memory_pages: self.memory_pages,
            prepared_resources: self.prepared_resources.clone(),
            mut_globals: self.mut_globals.clone(),
            tables: self.tables.clone(),
            table_nullness: self.table_nullness.clone(),
            has_initialize: self.has_initialize,
            failed_storage: std::sync::atomic::AtomicBool::new(self.storage_failed()),
            #[cfg(target_os = "linux")]
            layer_source: self.layer_source.clone(),
        }
    }

    fn fail_storage(&self) {
        self.failed_storage
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Activation refused because a read of the template's mapped storage failed:
/// its instances would run on memory it no longer holds. Load it again.
#[derive(Debug, thiserror::Error)]
#[error("the template's mapped storage failed a read; load it again before activating it")]
pub struct BackingFault;

impl TemplateImage {
    pub(in crate::wasm_sandbox) fn is_raw_for(
        &self,
        engine: &crate::wasm_sandbox::WasmSandbox,
    ) -> bool {
        self.inner.origin.is_none()
            && !self.inner.filesystem.has_application()
            && wasmtime::Engine::same(&engine.inner.wasmtime, self.inner.module().engine())
    }

    /// Immutable content identity, including any private application layer.
    pub fn identity(&self) -> ModuleHash {
        self.hash
    }
    pub fn abi_revision(&self) -> u32 {
        self.abi_rev
    }

    /// Keep caller-owned backing storage alive until this template and its instances are released.
    pub fn retain_storage(&mut self, owner: Arc<dyn Send + Sync>) {
        if Arc::get_mut(&mut self.inner).is_none() {
            self.inner = Arc::new(self.inner.share());
        }
        Arc::get_mut(&mut self.inner)
            .expect("the inner template is uniquely owned after cloning it in this function")
            .retained_storage
            .push(owner);
    }

    /// Bind immutable application files to a template and its snapshot identity.
    /// A template that is already shared, such as a runtime baseline, is left
    /// unchanged: the result is a new template sharing its code and memory.
    /// Fails on host-path collisions or if the template already has application files.
    pub fn with_application_files(self, files: crate::wasm_sandbox::GuestFiles) -> Result<Self> {
        if files.files().is_empty() {
            return Ok(self);
        }
        let filesystem = self.inner.filesystem.with_application(&files)?;
        self.bind_filesystem(filesystem)
    }

    fn bind_filesystem(
        mut self,
        filesystem: crate::wasm_sandbox::filesystem::GuestFileSystem,
    ) -> Result<Self> {
        if !filesystem.has_application() {
            return Ok(self);
        }
        if Arc::get_mut(&mut self.inner).is_none() {
            self.inner = Arc::new(self.inner.share());
        }
        let inner = Arc::get_mut(&mut self.inner)
            .ok_or_else(|| anyhow::anyhow!("a new template is already shared"))?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.application-template.v1\0");
        hash.update(&self.hash.0);
        hash.update(&postcard::to_allocvec(filesystem.application())?);
        self.hash = ModuleHash(*hash.finalize().as_bytes());
        inner.filesystem = filesystem;
        Ok(self)
    }

    /// Brings the template's initialization working set into the page cache,
    /// so a new instance's first faults on it hit memory. Cheap when it is
    /// already resident; call it off the dispatch path, at load and while the
    /// template is in use, since memory pressure can evict it.
    pub fn warm_page_cache(&self) -> Result<()> {
        if let Some(payloads) = &self.inner.activation_prefetch {
            payloads.warm()?;
        }
        Ok(())
    }

    /// Whether a read of this template's mapped storage failed. It then refuses
    /// activation, and a hibernation delta compared against it is wrong.
    pub fn storage_failed(&self) -> bool {
        self.inner.storage_failed()
    }

    pub(super) fn report_storage_failure(&self) {
        self.inner.fail_storage();
    }

    pub(super) fn same_backing(&self, other: &TemplateImage) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(super) fn supports_reservation(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.initialization_layer.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// The pre-initialised linear memory, shared rather than copied.
    #[cfg(any(test, feature = "test-util"))]
    pub fn memory_image_arc(&self) -> Arc<crate::wasm_sandbox::image::MemoryLayer> {
        Arc::clone(&self.inner.image)
    }

    /// Number of numeric mutable globals captured in every instance snapshot.
    #[cfg(any(test, feature = "test-util"))]
    pub fn mutable_global_count(&self) -> usize {
        self.inner.mut_globals.len()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn memory_pages(&self) -> u32 {
        self.inner.memory_pages
    }

    pub fn has_initialize(&self) -> bool {
        self.inner.has_initialize
    }
}

/// Names of exported mutable globals, ordered by module global index. Only
/// exported globals are reachable through wasmtime's public API, so a mutable
/// global a guest does not export is invisible to hibernation.
pub(crate) fn exported_mutable_globals(wasm: &[u8]) -> Result<Vec<String>> {
    let mut mutability: Vec<bool> = Vec::new();
    let mut exports: Vec<(String, u32)> = Vec::new();

    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        match payload? {
            wasmparser::Payload::ImportSection(r) => {
                for imp in r.into_imports() {
                    if let wasmparser::TypeRef::Global(g) = imp?.ty {
                        mutability.push(g.mutable);
                    }
                }
            }
            wasmparser::Payload::GlobalSection(r) => {
                for g in r {
                    mutability.push(g?.ty.mutable);
                }
            }
            wasmparser::Payload::ExportSection(r) => {
                for e in r {
                    let e = e?;
                    if e.kind == wasmparser::ExternalKind::Global {
                        exports.push((e.name.to_string(), e.index));
                    }
                }
            }
            _ => {}
        }
    }

    exports.retain(|(_, idx)| mutability.get(*idx as usize).copied().unwrap_or(false));
    exports.sort_by_key(|(_, idx)| *idx);
    Ok(exports.into_iter().map(|(n, _)| n).collect())
}

/// Names of exported tables, in export order.
pub(crate) fn exported_tables(wasm: &[u8]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        if let wasmparser::Payload::ExportSection(r) = payload? {
            for e in r {
                let e = e?;
                if e.kind == wasmparser::ExternalKind::Table {
                    out.push(e.name.to_string());
                }
            }
        }
    }
    Ok(out)
}

/// The cheap structural checks the validator also makes, repeated here so a
/// second linear memory or an undeclared import never reaches a slot, and so
/// the error names the offender rather than wasmtime's "unknown import".
pub(crate) fn structural_check(wasm: &[u8]) -> Result<()> {
    let mut memories = 0usize;
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        match payload? {
            wasmparser::Payload::MemorySection(r) => {
                for m in r {
                    let m = m?;
                    memories += 1;
                    if m.shared {
                        bail!("V2: shared memory is not permitted");
                    }
                    if m.memory64 {
                        bail!("V3: 64-bit linear memory is not permitted");
                    }
                }
            }
            wasmparser::Payload::ImportSection(r) => {
                for imp in r.into_imports() {
                    let imp = imp?;
                    if let wasmparser::TypeRef::Memory(_) = imp.ty {
                        memories += 1;
                    }
                    let declared =
                        isoplane_contracts::guest::imports::is_declared(imp.module, imp.name)
                            || isoplane_contracts::guest::pal::lookup(imp.module, imp.name)
                                .is_some();
                    if !declared {
                        bail!(
                            "V1: undeclared import `{}::{}`; neither `isoplane:platform` nor the \
                             WASI PAL whitelist declares it",
                            imp.module,
                            imp.name
                        );
                    }
                }
            }
            _ => {}
        }
    }
    if memories != 1 {
        bail!("V3: exactly one linear memory is required, found {memories}");
    }
    Ok(())
}

/// The executable loader checks this metadata before mapping compiled
/// code. It also supplies the names needed alongside the `.cwasm` file.
#[derive(Serialize, Deserialize)]
pub(crate) struct ArtifactMeta {
    pub magic: [u8; 8],
    pub format: u32,
    pub(in crate::wasm_sandbox) abi_rev: u32,
    pub module_hash: [u8; 32],
    pub engine_fingerprint: String,
    /// blake3 of the `.cwasm`, checked before the file is mapped.
    pub cwasm_hash: [u8; 32],
    pub mut_global_names: Vec<String>,
    pub table_names: Vec<String>,
}

pub(crate) const ARTIFACT_MAGIC: [u8; 8] = *b"ISOPTMPL";
pub const ARTIFACT_FORMAT: u32 = 7;

mod activation;
#[cfg(any(test, feature = "test-util"))]
pub use activation::InstanceSource;
pub use activation::{ActivationImage, ImageReload, ReloadedTemplateDiffers};

pub mod application;

mod serving;
pub use serving::{Prefetched, ServingTemplate};
