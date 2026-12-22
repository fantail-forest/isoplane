use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{Manifest, PreparedError, Result};
use crate::wasm_sandbox::image::{FileBacking, ImageBacking, TemplateGlobal, TemplateTable};
use crate::wasm_sandbox::{
    image::{MemoryLayer, TemplateImage},
    GuestFiles, ModuleHash, RestoredImage,
};

#[derive(Serialize, Deserialize)]
pub(super) struct State {
    prefetch: Vec<super::ReadAhead>,
    application_files: crate::wasm_sandbox::GuestFiles,
    memory_pages: u32,
    prepared_resources: isoplane_contracts::guest::native_io::PreparedResources,
    mut_globals: Vec<TemplateGlobal>,
    tables: Vec<TemplateTable>,
    table_nullness: Vec<Vec<bool>>,
    has_initialize: bool,
}

impl State {
    pub(super) fn capture(template: &TemplateImage) -> Self {
        let inner = &template.inner;
        Self {
            prefetch: Vec::new(),
            application_files: inner.filesystem.application().clone(),
            memory_pages: inner.memory_pages,
            prepared_resources: inner.prepared_resources.clone(),
            mut_globals: inner.mut_globals.clone(),
            tables: inner.tables.clone(),
            table_nullness: inner.table_nullness.clone(),
            has_initialize: inner.has_initialize,
        }
    }

    /// The stored shape remains the template's. Only values established
    /// by the completed initializer replace the original state.
    pub(super) fn initialized(
        template: &TemplateImage,
        captured: &crate::wasm_sandbox::image::CapturedState,
        resources: isoplane_contracts::guest::native_io::PreparedResources,
        kind: super::LayerKind,
        prefetch: Vec<super::ReadAhead>,
    ) -> Self {
        let mut state = Self::capture(template);
        state.memory_pages = captured.memory_pages;
        state.prepared_resources = resources;
        state.has_initialize = kind == super::LayerKind::RuntimeBaseline;
        for (global, &value) in state.mut_globals.iter_mut().zip(&captured.globals) {
            global.value = value;
        }
        state.prefetch = prefetch;
        state
    }

    pub(super) fn read_ahead(&self) -> &[super::ReadAhead] {
        &self.prefetch
    }

    pub(super) fn filesystem(
        &self,
        platform: &crate::wasm_sandbox::GuestFiles,
    ) -> Result<crate::wasm_sandbox::filesystem::GuestFileSystem> {
        crate::wasm_sandbox::filesystem::GuestFileSystem::mount(platform, &self.application_files)
            .map_err(|error| PreparedError::Engine(error.into()))
    }

    pub(super) fn validate(&self, image: &MemoryLayer, max_memory_bytes: u64) -> Result<()> {
        if u64::from(self.memory_pages) * isoplane_contracts::guest::WASM_PAGE_SIZE as u64
            != image.len() as u64
            || image.len() as u64 > max_memory_bytes
        {
            return Err(PreparedError::Invalid("initial memory dimensions"));
        }
        if self.tables.len() != self.table_nullness.len()
            || self
                .tables
                .iter()
                .zip(&self.table_nullness)
                .any(|(table, bits)| table.elements != bits.len() as u64)
        {
            return Err(PreparedError::Invalid("initial table dimensions"));
        }
        let mut names = HashSet::new();
        for name in self
            .mut_globals
            .iter()
            .map(|global| &global.name)
            .chain(self.tables.iter().map(|table| &table.name))
        {
            if name.is_empty() || !names.insert(name) {
                return Err(PreparedError::Invalid(
                    "duplicate or empty state export name",
                ));
            }
        }
        Ok(())
    }
}

impl TemplateImage {
    pub(super) fn restore(
        platform: &GuestFiles,
        native: Arc<super::native::LinkedModule>,
        manifest: &Manifest,
        digest: [u8; 32],
        state: State,
        image: MemoryLayer,
        files: Option<FileBacking>,
    ) -> Result<RestoredImage> {
        let filesystem = state.filesystem(platform)?;
        Ok(RestoredImage {
            identity: manifest.identity,
            template: TemplateImage {
                hash: ModuleHash(manifest.module_hash),
                abi_rev: manifest.abi_rev,
                inner: Arc::new(ImageBacking {
                    origin: Some(super::super::VerifiedOrigin {
                        module: ModuleHash(manifest.module_hash),
                        sha256: digest,
                    }),
                    retained_storage: Vec::new(),
                    files: files.map(Arc::new),
                    filesystem,
                    native,
                    image: Arc::new(image),
                    memory_pages: state.memory_pages,
                    prepared_resources: state.prepared_resources,
                    mut_globals: state.mut_globals,
                    tables: state.tables,
                    table_nullness: state.table_nullness,
                    has_initialize: state.has_initialize,
                    failed_storage: Default::default(),
                }),
            },
        })
    }
}
