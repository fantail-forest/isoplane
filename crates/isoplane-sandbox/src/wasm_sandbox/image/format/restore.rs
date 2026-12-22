//! The source of a restore determines which identity it must prove.
//! The reader has no store pool, linker, watchdog or authority to compile.
use super::super::{memory::ImageStorage, FileBacking, MemoryLayer};
#[cfg(target_os = "linux")]
use super::layer;
use super::{
    files, matching_base, native, state, ImageMismatch, ImageTarget, Manifest, NativeLoad,
    PreparedError, PreparedIdentity, PreparedTemplate, PreparedTemplateData, ReadAhead, Result,
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::WasmSandbox;
use crate::wasm_sandbox::{image::TemplateImage, GuestFiles, RestoredImage};
use std::path::Path;

/// The evidence supplied by the provider holding this directory. Only an
/// image captured as a layer can be restored with a base.
pub enum ImageSelection<'a> {
    /// Match the complete identity derived from local inputs.
    Inputs {
        identity: PreparedIdentity,
        base: Option<&'a RestoredImage>,
    },
    /// Match the exact manifest selected for this runtime. A layer uses
    /// native code already verified with its base.
    Installed {
        manifest_sha256: [u8; 32],
        runtime_profile: [u8; 32],
        native: NativeLoad,
        base: Option<&'a RestoredImage>,
    },
    /// Verify all persisted bytes against the pinned manifest and the
    /// exact runtime build request, even if the module is already loaded.
    Baseline {
        manifest_sha256: [u8; 32],
        identity: PreparedIdentity,
    },
}

/// A checked manifest and the precise baseline it names. Decide whether
/// native verification can be shared only after both have matched.
struct SelectedManifest<'a> {
    manifest: Manifest,
    digest: [u8; 32],
    base: Option<&'a TemplateImage>,
    native: NativeLoad,
}

impl<'a> ImageSelection<'a> {
    fn verify(self, directory: &Path, target: ImageTarget<'_>) -> Result<SelectedManifest<'a>> {
        let required = match &self {
            Self::Inputs { .. } => None,
            Self::Installed {
                manifest_sha256, ..
            }
            | Self::Baseline {
                manifest_sha256, ..
            } => Some(*manifest_sha256),
        };
        let (manifest, digest) = files::read_manifest_receipt(directory, required)?;
        let (expected, base, native) = match self {
            Self::Inputs { identity, base } => (identity, base, NativeLoad::ShareVerified),
            Self::Installed {
                runtime_profile,
                native,
                base,
                ..
            } => {
                if manifest.identity.runtime_profile != runtime_profile {
                    return Err(PreparedError::Incompatible(ImageMismatch::Profile(
                        "prepared runtime profile",
                    )));
                }
                (manifest.identity, base, native)
            }
            Self::Baseline { identity, .. } => (identity, None, NativeLoad::VerifyPublication),
        };
        manifest.check(target, expected)?;
        let base = matching_base(&manifest, base)?;
        Ok(SelectedManifest {
            manifest,
            digest,
            base,
            native,
        })
    }
}

pub(in crate::wasm_sandbox) struct ImageReader<'a> {
    target: ImageTarget<'a>,
    platform: &'a GuestFiles,
    natives: &'a native::NativeIndex,
}

impl<'a> ImageReader<'a> {
    pub(in crate::wasm_sandbox) fn new(
        compiler: &'a str,
        memory_limit: u64,
        platform: &'a GuestFiles,
        natives: &'a native::NativeIndex,
    ) -> Self {
        Self {
            target: ImageTarget {
                compiler,
                memory_limit,
            },
            platform,
            natives,
        }
    }

    pub(in crate::wasm_sandbox) fn manifest_sha256(&self, directory: &Path) -> Result<[u8; 32]> {
        let (manifest, digest) = files::read_manifest_receipt(directory, None)?;
        manifest.check(self.target, manifest.identity)?;
        Ok(digest)
    }
}

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    /// Decodes successful output from the host's local preparation compiler.
    ///
    /// # Safety
    /// The bytes must come exclusively from the controlled local compiler selected by the host.
    /// Customer-supplied native output is never admissible; checksums do not establish its origin.
    pub unsafe fn decode_builder_output(
        &self,
        bytes: &[u8],
        expected: PreparedIdentity,
    ) -> Result<PreparedTemplate> {
        // SAFETY: the caller guarantees these bytes originate exclusively from the trusted builder.
        unsafe { self.image_reader().decode(bytes, expected, None) }
    }

    /// Restore an independently constructed fixture with the same reader as capture.
    pub fn restore_capture(
        &self,
        product: &PreparedTemplate,
        base: Option<&RestoredImage>,
        storage: &Path,
    ) -> Result<RestoredImage> {
        self.image_reader().product(product, base, storage)
    }
}

impl ImageTarget<'_> {
    fn product_contents(
        self,
        prepared: &PreparedTemplateData,
        base: Option<&TemplateImage>,
    ) -> Result<(state::State, MemoryLayer)> {
        prepared.verify_payloads()?;
        let [_, baseline, state] = &prepared.payloads;
        let state = postcard::from_bytes(state)?;
        let image = self.contents(ImageStorage::Owned(baseline.clone()), base, &state)?;
        Ok((state, image))
    }

    /// Stored files and in-memory captures use the same dimensions,
    /// growth limits and baseline-relative interpretation.
    fn contents(
        self,
        baseline: ImageStorage,
        base: Option<&TemplateImage>,
        state: &state::State,
    ) -> Result<MemoryLayer> {
        let image = MemoryLayer::from_storage_over(
            baseline,
            base.map(|base| base.inner.image.clone()),
            self.memory_limit as usize,
        )
        .map_err(PreparedError::Invalid)?;
        state.validate(&image, self.memory_limit)?;
        Ok(image)
    }
}

impl ImageReader<'_> {
    pub(in crate::wasm_sandbox::image) fn target(&self) -> ImageTarget<'_> {
        self.target
    }

    /// # Safety
    /// Only the controlled host compiler may produce these immutable bytes.
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) unsafe fn decode(
        &self,
        bytes: &[u8],
        expected: PreparedIdentity,
        base: Option<&RestoredImage>,
    ) -> Result<PreparedTemplate> {
        let data: PreparedTemplateData = postcard::from_bytes(bytes)?;
        self.verify_product(&PreparedTemplate { data: data.into() }, expected, base)
    }

    pub(in crate::wasm_sandbox) fn verify_product(
        &self,
        product: &PreparedTemplate,
        expected: PreparedIdentity,
        base: Option<&RestoredImage>,
    ) -> Result<PreparedTemplate> {
        let prepared = &product.data;
        prepared.manifest.check(self.target, expected)?;
        let base = matching_base(&prepared.manifest, base)?;
        let (state, _) = self.target.product_contents(prepared, base)?;
        state.filesystem(self.platform)?;
        Ok(product.clone())
    }

    /// Linux keeps the mappings after the private directory is unlinked.
    #[cfg(target_os = "linux")]
    pub(in crate::wasm_sandbox::image) fn product(
        &self,
        product: &PreparedTemplate,
        base: Option<&RestoredImage>,
        storage: &Path,
    ) -> Result<RestoredImage> {
        let directory =
            tempfile::tempdir_in(storage).map_err(|error| PreparedError::Engine(error.into()))?;
        let path = directory.path().join("prepared");
        product.write_snapshot(&path)?;
        let selection = ImageSelection::Inputs {
            identity: product.data.manifest.identity,
            base,
        };
        // SAFETY: the product comes from local capture or its trusted decoder.
        // These immutable, private files live through restore. Unlinking them
        // leaves the mappings intact and the base retains its own files.
        unsafe { self.restore(&path, selection, &[]) }
    }

    /// macOS and Windows copy the template into each activation. Keep its
    /// bytes in memory to avoid leaving a mapped file behind on Windows.
    #[cfg(not(target_os = "linux"))]
    pub(in crate::wasm_sandbox::image) fn product(
        &self,
        product: &PreparedTemplate,
        base: Option<&RestoredImage>,
        _storage: &Path,
    ) -> Result<RestoredImage> {
        use std::io::Write;
        let manifest = &product.data.manifest;
        manifest.check(self.target, manifest.identity)?;
        let base = matching_base(manifest, base)?;
        let (state, image) = self.target.product_contents(&product.data, base)?;
        let native = &product.data.payloads[0];
        let selected = self
            .natives
            .select(manifest, base, NativeLoad::ShareVerified);
        let native = selected.resolve(|| {
            let mut copy =
                native::NativeCopy::new().map_err(|error| PreparedError::Engine(error.into()))?;
            copy.write_all(native)
                .map_err(|error| PreparedError::Engine(error.into()))?;
            // SAFETY: the bytes match the verified manifest of a local capture or trusted builder.
            unsafe { copy.deserialize(self.natives) }
                .map_err(|error| PreparedError::Engine(error.into()))
        })?;
        TemplateImage::restore(
            self.platform,
            native,
            manifest,
            manifest.sha256()?,
            state,
            image,
            None,
        )
    }

    /// # Safety
    /// Requires the compiler provenance and immutable storage of
    /// WasmSandbox::restore_image for every mapped file.
    pub(in crate::wasm_sandbox) unsafe fn restore(
        &self,
        directory: &Path,
        selection: ImageSelection<'_>,
        prefetch: &[ReadAhead],
    ) -> Result<RestoredImage> {
        let SelectedManifest {
            manifest,
            digest,
            base,
            native,
        } = selection.verify(directory, self.target)?;
        let selected = self.natives.select(&manifest, base, native);
        let files::Verified {
            native,
            baseline,
            state,
            working_set,
        } = files::open_verified(directory, &manifest, selected.needs_payload(), prefetch)?;
        #[cfg(target_os = "linux")]
        // SAFETY: the provider keeps the backing immutable. The image
        // watches it for the lifetime of the mapping.
        let (baseline, layer_file) = unsafe { baseline.into_layer(directory)? };
        #[cfg(not(target_os = "linux"))]
        let baseline = ImageStorage::Owned(baseline.into_bytes());
        let image = self.target.contents(baseline, base, &state)?;
        let native = selected.resolve(|| {
            let verified =
                native.ok_or(PreparedError::Invalid("native payload was not verified"))?;
            tracing::info_span!("template_native_deserialize")
                .in_scope(|| {
                    // SAFETY: the caller guarantees controlled local compiler origin; the verified
                    // private copy holds exactly the payload recorded in the manifest.
                    unsafe { verified.deserialize(self.natives) }
                })
                .map_err(|e| PreparedError::Engine(e.into()))
        })?;
        #[cfg(target_os = "linux")]
        let layer = layer::from_file(layer_file, &image, base)?;
        working_set.warm()?;
        let files = FileBacking {
            #[cfg(target_os = "linux")]
            layer,
            working_set,
        };
        TemplateImage::restore(
            self.platform,
            native,
            &manifest,
            digest,
            state,
            image,
            Some(files),
        )
    }
}
