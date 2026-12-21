use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{Manifest, PreparedError, Result};
use crate::wasm_sandbox::image::{ImageBacking, TemplateGlobal, TemplateTable};
use crate::wasm_sandbox::{
    image::{MemoryLayer, TemplateImage},
    GuestFiles, ModuleHash, RestoredImage,
};

#[derive(Serialize, Deserialize)]
pub(super) struct State {
    pub(super) prefetch: Vec<super::ReadAhead>,
    pub(super) application_files: crate::wasm_sandbox::GuestFiles,
    pub(super) memory_pages: u32,
    pub(super) prepared_resources: isoplane_contracts::guest::native_io::PreparedResources,
    pub(super) mut_globals: Vec<TemplateGlobal>,
    pub(super) tables: Vec<TemplateTable>,
    pub(super) table_nullness: Vec<Vec<bool>>,
    pub(super) has_initialize: bool,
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
                    #[cfg(target_os = "linux")]
                    initialization_layer: None,
                    activation_prefetch: None,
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
                    #[cfg(target_os = "linux")]
                    layer_source: None,
                }),
            },
        })
    }
}
