//! Immutable template state, native code and verified image mappings.
mod application;
mod capture;
// Standalone checkpoint exercises never run during serving or reclamation.
#[cfg(any(test, feature = "test-util"))]
pub mod checkpoint;
mod executable;
#[cfg(target_os = "linux")]
mod fault;
mod format;
mod mapping;
mod memory;
mod residency;
mod state;

pub use application::ApplicationCapture;
pub(super) use application::ApplicationSource;
pub(super) use capture::{CaptureBasis, CaptureState, CaptureTarget};
pub use capture::{CaptureOutput, PreparationStatistics, VerifiedCapture};
#[cfg(target_os = "linux")]
pub(super) use fault::install as install_fault_handler;
pub use format::{
    ImageMismatch, ImageSelection, NativeLoad, PreparedError, PreparedFile, PreparedIdentity,
    PreparedPayload, PreparedTemplate, ReadAhead,
};
pub(super) use format::{ImageReader, LinkedModule, NativeIndex};
pub(super) use mapping::{ImageResources, MappedExports};
pub use memory::MemoryLayer;
#[cfg(any(test, feature = "test-util"))]
pub use memory::IMAGE_PAGE_BYTES;
pub use state::CapturedState;
#[cfg(any(test, feature = "test-util"))]
pub use state::{GlobalValue, SnapshotError};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use wasmtime::Module;

/// An exported mutable global and the value its template holds.
#[derive(Clone, Serialize, Deserialize)]
struct TemplateGlobal {
    /// The global's export name.
    name: String,
    /// The value an instance of the template starts with.
    value: state::GlobalValue,
}

/// An exported table and its size once the template is instantiated.
#[derive(Clone, Serialize, Deserialize)]
struct TemplateTable {
    /// The table's export name.
    name: String,
    /// The number of elements the instantiated table holds.
    elements: u64,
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
    pub(super) fn matches_baseline(
        &self,
        runtime: &crate::wasm_sandbox::runtime::StoreRuntime,
        identity: format::PreparedIdentity,
    ) -> bool {
        self.identity == identity
            && self.has_initialize()
            && !self.template.inner.filesystem.has_application()
            && self.template.check_engine(runtime).is_ok()
    }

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

/// The verified files stay pinned until the last mapping is gone.
/// A product decoded directly from memory has no files to warm.
struct FileBacking {
    #[cfg(target_os = "linux")]
    layer: Option<MappedLayer>,
    working_set: format::WorkingSet,
}

#[cfg(target_os = "linux")]
struct MappedLayer {
    image: wasmtime::CowMemoryImage,
    /// Overlays map unchanged pages from this exact baseline.
    source: wasmtime::CowMemorySource,
}

struct ImageBacking {
    /// Issued only when a prepared manifest has actually been verified.
    origin: Option<VerifiedOrigin>,
    files: Option<Arc<FileBacking>>,
    filesystem: crate::wasm_sandbox::filesystem::GuestFileSystem,
    /// The compiled module. Prepared templates with the same native payload
    /// share one, and holding it keeps its engine's index entry alive.
    native: Arc<LinkedModule>,
    /// Restored stores share this post-initialization memory image.
    image: Arc<MemoryLayer>,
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
    // Release storage leases after the mappings that depend on them.
    retained_storage: Vec<Arc<dyn Send + Sync>>,
}

impl ImageBacking {
    fn module(&self) -> &Module {
        self.native.module()
    }

    fn storage_failed(&self) -> bool {
        self.failed_storage
            .load(std::sync::atomic::Ordering::Acquire)
            || self.image.storage_failed()
    }

    #[cfg(target_os = "linux")]
    fn mapped_layer(&self) -> Option<&MappedLayer> {
        self.files.as_ref()?.layer.as_ref()
    }

    fn fail_storage(&self) {
        self.failed_storage
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Clone for ImageBacking {
    /// A copy that shares this template's code, memory and mapped storage.
    fn clone(&self) -> Self {
        Self {
            origin: self.origin,
            retained_storage: self.retained_storage.clone(),
            files: self.files.clone(),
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
        }
    }
}

/// Activation refused because a read of the template's mapped storage failed:
/// its instances would run on memory it no longer holds. Load it again.
#[derive(Debug, thiserror::Error)]
#[error("the template's mapped storage failed a read; load it again before activating it")]
pub struct BackingFault;

impl BackingFault {
    /// A mapped read fault or a failed backing operation requires a fresh image.
    pub(super) fn matches(error: &anyhow::Error) -> bool {
        error.is::<Self>() || error.chain().any(|cause| cause.is::<std::io::Error>())
    }
}

impl TemplateImage {
    pub(in crate::wasm_sandbox) fn is_raw_for(
        &self,
        runtime: &crate::wasm_sandbox::runtime::StoreRuntime,
    ) -> bool {
        self.inner.origin.is_none()
            && !self.inner.filesystem.has_application()
            && runtime.owns_module(self.inner.module())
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
        Arc::make_mut(&mut self.inner).retained_storage.push(owner);
    }

    /// Bind immutable application files to a template and its snapshot identity.
    /// A template that is already shared, such as a runtime baseline, is left
    /// unchanged: the result is a new template sharing its code and memory.
    /// Fails on host-path collisions or if the template already has application files.
    pub fn with_application_files(self, files: crate::wasm_sandbox::GuestFiles) -> Result<Self> {
        if files.is_empty() {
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
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.application-template.v1\0");
        hash.update(&self.hash.0);
        hash.update(&postcard::to_allocvec(filesystem.application())?);
        self.hash = ModuleHash(*hash.finalize().as_bytes());
        Arc::make_mut(&mut self.inner).filesystem = filesystem;
        Ok(self)
    }

    /// Brings the template's initialization working set into the page cache,
    /// so a new instance's first faults on it hit memory. Cheap when it is
    /// already resident; call it off the dispatch path, at load and while the
    /// template is in use, since memory pressure can evict it.
    pub fn warm_page_cache(&self) -> Result<()> {
        if let Some(files) = &self.inner.files {
            files.working_set.warm()?;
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

    fn same_backing(&self, other: &TemplateImage) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(super) fn supports_reservation(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.mapped_layer().is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// The pre-initialised linear memory, shared rather than copied.
    #[cfg(any(test, feature = "test-util"))]
    pub fn memory_image_arc(&self) -> Arc<MemoryLayer> {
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

mod publication;
pub(super) use publication::PublishedImage;
pub use publication::{ImageSource, ReloadedTemplateDiffers};
