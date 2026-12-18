use super::{
    files, state::State, Manifest, PreparedError, PreparedIdentity, PreparedPayload,
    PreparedTemplate, PreparedTemplateData, ReadAhead, Result, FORMAT, MAGIC,
};
use crate::wasm_sandbox::{MappedState, TemplateImage, WasmSandbox};

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    /// Compile once, then map the unchanged code before observing initialization's working set.
    pub fn load_layer_source(&self, wasm: &[u8]) -> crate::wasm_sandbox::Result<TemplateImage> {
        use std::io::Write as _;
        let source = self.load_template(wasm)?;
        let mut copy = super::native::NativeCopy::new()?;
        copy.write_all(&source.inner.module().serialize()?)?;
        // SAFETY: this engine compiled these bytes.
        let module = unsafe { copy.deserialize(&self.inner.wasmtime) }?;
        self.finish_template(
            module,
            source.hash,
            source
                .inner
                .mut_globals
                .iter()
                .map(|global| global.name.clone())
                .collect(),
            source
                .inner
                .tables
                .iter()
                .map(|table| table.name.clone())
                .collect(),
        )
    }

    /// Capture a completed initializer without recompiling its code. Refuses unsupported live state.
    /// The preparation caller must first instrument and admit the module, including all mutable
    /// exports and the restrictions on passive segments and function-table mutation.
    #[cfg(feature = "rust-guests")]
    pub fn prepare_initialized_template(
        &self,
        template: &TemplateImage,
        instance: &mut MappedState,
        identity: PreparedIdentity,
        resources: isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<PreparedTemplate> {
        template.encode_layer(
            self.image_target(),
            instance,
            identity,
            resources,
            LayerKind::Application,
        )
    }

    /// Capture a completed runtime-only initializer as a base: a template
    /// that still runs the application's initializer, and that application
    /// templates are captured as layers over.
    pub fn prepare_runtime_baseline(
        &self,
        template: &TemplateImage,
        instance: &mut MappedState,
        identity: PreparedIdentity,
        resources: isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<PreparedTemplate> {
        template.encode_layer(
            self.image_target(),
            instance,
            identity,
            resources,
            LayerKind::RuntimeBaseline,
        )
    }

    /// Capture an application's completed initializer, run on an activation
    /// of `base`, as a layer over it: only memory that differs from `base` is
    /// stored, and the native code is `base`'s. `base` must be loaded from a
    /// published runtime baseline.
    pub fn prepare_initialized_template_over(
        &self,
        base: &TemplateImage,
        instance: &mut MappedState,
        identity: PreparedIdentity,
        resources: isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<PreparedTemplate> {
        base.encode_layer(
            self.image_target(),
            instance,
            identity,
            resources,
            LayerKind::Over,
        )
    }
}

impl TemplateImage {
    pub(in crate::wasm_sandbox::image) fn encode_layer(
        &self,
        target: super::ImageTarget<'_>,
        instance: &mut MappedState,
        identity: PreparedIdentity,
        resources: isoplane_contracts::guest::native_io::PreparedResources,
        capture: LayerKind,
    ) -> Result<PreparedTemplate> {
        if !instance.completed_for(self) {
            return Err(PreparedError::Invalid(
                "layer requires its own successfully completed initializer",
            ));
        }
        let base = match capture {
            LayerKind::Over => Some(self.inner.origin.map(|m| m.module.0).ok_or(
                PreparedError::Invalid("a base template must be loaded from a published baseline"),
            )?),
            #[cfg(feature = "rust-guests")]
            LayerKind::Application => None,
            LayerKind::RuntimeBaseline => None,
        };
        let memory = instance.memory();
        let memory_ranges =
            super::residency::present_ranges(memory.as_ptr() as usize, memory.len())
                .map_err(|error| PreparedError::Engine(error.into()))?;
        let mut prefetch = Vec::new();
        if base.is_none() {
            let native_range = self.inner.module().image_range();
            let native_address = native_range.start as usize;
            let native_length = native_range.end as usize - native_address;
            let native_ranges = super::residency::present_ranges(native_address, native_length)
                .map_err(|error| PreparedError::Engine(error.into()))?;
            prefetch.extend(native_ranges.into_iter().map(|range| ReadAhead {
                payload: PreparedPayload::Native,
                offset_bytes: range.start,
                length_bytes: range.end - range.start,
            }));
        }
        let captured = instance
            .capture_mutable_state()
            .map_err(PreparedError::Engine)?;
        let mut state = State::capture(self);
        state.memory_pages = captured.memory_pages;
        state.prepared_resources = resources;
        state.has_initialize = capture == LayerKind::RuntimeBaseline;
        for (global, captured_value) in state.mut_globals.iter_mut().zip(captured.globals) {
            global.value = captured_value;
        }
        let image = match capture {
            LayerKind::Over => crate::wasm_sandbox::MemoryLayer::from_overlay(
                instance.memory(),
                &self.inner.image,
                &memory_ranges,
                target.memory_limit as usize,
            ),
            #[cfg(feature = "rust-guests")]
            LayerKind::Application => {
                crate::wasm_sandbox::MemoryLayer::from_layer(instance.memory(), &memory_ranges)
            }
            LayerKind::RuntimeBaseline => {
                crate::wasm_sandbox::MemoryLayer::from_layer(instance.memory(), &memory_ranges)
            }
        }
        .map_err(PreparedError::Invalid)?;
        let selected = image.layer_prefetch();
        if !selected.is_empty() {
            prefetch.push(ReadAhead {
                payload: PreparedPayload::Baseline,
                offset_bytes: selected.start,
                length_bytes: selected.end - selected.start,
            });
        }
        state.prefetch = prefetch;
        state.validate(&image, target.memory_limit)?;
        let native = match base {
            Some(_) => Vec::new(),
            None => self
                .inner
                .module()
                .serialize()
                .map_err(|error| PreparedError::Engine(error.into()))?,
        };
        let payloads = [
            native,
            image.encoded().to_vec(),
            postcard::to_allocvec(&state)?,
        ];
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.initialization-layer.v1\0");
        hash.update(&self.hash.0);
        hash.update(&postcard::to_allocvec(&identity)?);
        hash.update(&postcard::to_allocvec(&base)?);
        for bytes in &payloads {
            hash.update(blake3::hash(bytes).as_bytes());
        }
        Ok(PreparedTemplate {
            data: PreparedTemplateData {
                manifest: Manifest {
                    magic: MAGIC,
                    format: FORMAT,
                    abi_rev: self.abi_rev,
                    engine: target.compiler.to_owned(),
                    identity,
                    module_hash: *hash.finalize().as_bytes(),
                    files: std::array::from_fn(|index| files::FileRecord::new(&payloads[index])),
                    base,
                },
                payloads,
            },
        })
    }
}

impl WasmSandbox {
    /// As [`WasmSandbox::load_prepared_product_in`], for a template captured as a layer over `base`.
    pub fn load_prepared_product_over_in(
        &self,
        base: &crate::wasm_sandbox::RestoredImage,
        product: &PreparedTemplate,
        storage: &std::path::Path,
    ) -> Result<crate::wasm_sandbox::RestoredImage> {
        self.load_product(product, Some(base), storage)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::wasm_sandbox::image) enum LayerKind {
    /// The whole initialization, as a complete layer.
    #[cfg(feature = "rust-guests")]
    Application,
    /// The runtime-only initialization, as a complete layer that still runs
    /// the application's initializer.
    RuntimeBaseline,
    /// The application's initialization over a loaded runtime baseline, as
    /// a layer over it.
    Over,
}

/// Maps a layer's own baseline file and, for a layer over a base, the base's.
/// Returns the layer's own source, for layers captured over this one.
#[cfg(target_os = "linux")]
pub(super) fn from_file(
    file: std::fs::File,
    image: &crate::wasm_sandbox::MemoryLayer,
    base: Option<&wasmtime::CowMemorySource>,
) -> Result<(wasmtime::CowMemorySource, wasmtime::CowMemoryImage)> {
    // SAFETY: callers provide the same verified immutable descriptor used for admission;
    // the source retains it and its mapping through every image and allocator slot that
    // references it.
    let own = unsafe { wasmtime::CowMemorySource::from_file(file) }
        .map_err(|error| PreparedError::Engine(error.into()))?;
    let (sources, extents) = match base {
        Some(base) => (vec![base.clone(), own.clone()], image.layer_extents(1)),
        None => (vec![own.clone()], image.layer_extents(0)),
    };
    let mapped = wasmtime::CowMemoryImage::from_sources(&sources, image.len(), extents)
        .map_err(|error| PreparedError::Engine(error.into()))?;
    Ok((own, mapped))
}

#[cfg(target_os = "linux")]
pub(super) fn attach(
    template: &mut TemplateImage,
    (source, image): (wasmtime::CowMemorySource, wasmtime::CowMemoryImage),
) -> Result<()> {
    let inner = std::sync::Arc::get_mut(&mut template.inner).ok_or(PreparedError::Invalid(
        "new layered template is already shared",
    ))?;
    inner.initialization_layer = Some(image);
    inner.layer_source = Some(source);
    Ok(())
}
