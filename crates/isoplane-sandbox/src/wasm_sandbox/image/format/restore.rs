//! The source of a restore determines which identity it must prove.
//! The reader has no store pool, linker, watchdog or authority to compile.
use super::super::{memory::ImageStorage, MemoryLayer};
#[cfg(target_os = "linux")]
use super::layer;
use super::{
    files, matching_base, native, prefetch, state, ImageMismatch, ImageTarget, Manifest,
    NativeLoad, PreparedError, PreparedIdentity, PreparedTemplate, PreparedTemplateData, ReadAhead,
    Result,
};
use crate::wasm_sandbox::{GuestFiles, RestoredImage, TemplateImage, WasmSandbox};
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
    base: Option<&'a TemplateImage>,
    native: NativeLoad,
}

impl<'a> ImageSelection<'a> {
    fn verify(self, directory: &Path, target: ImageTarget<'_>) -> Result<SelectedManifest<'a>> {
        let (manifest, expected, base, native) = match self {
            ImageSelection::Inputs { identity, base } => {
                let (manifest, _) = files::read_manifest_receipt(directory)?;
                (manifest, identity, base, NativeLoad::ShareVerified)
            }
            ImageSelection::Installed {
                manifest_sha256,
                runtime_profile,
                native,
                base,
            } => {
                let (manifest, digest) = files::read_manifest_receipt(directory)?;
                if digest != manifest_sha256 {
                    return Err(PreparedError::Incompatible(ImageMismatch::Digest));
                }
                let identity = manifest.identity;
                if identity.runtime_profile != runtime_profile {
                    return Err(PreparedError::Incompatible(ImageMismatch::Profile(
                        "prepared runtime profile",
                    )));
                }
                (manifest, identity, base, native)
            }
            ImageSelection::Baseline {
                manifest_sha256,
                identity,
            } => {
                let manifest = files::read_manifest_by_digest(directory, manifest_sha256)?;
                (manifest, identity, None, NativeLoad::VerifyPublication)
            }
        };
        manifest.check(target, expected)?;
        let base = matching_base(&manifest, base)?;
        Ok(SelectedManifest {
            manifest,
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

impl WasmSandbox {
    pub(in crate::wasm_sandbox) fn image_reader(&self) -> ImageReader<'_> {
        ImageReader {
            target: self.image_target(),
            platform: self.platform_files(),
            natives: self.native_images(),
        }
    }

    /// Checks a published manifest and returns its content digest for local selection.
    pub fn prepared_manifest_sha256(&self, directory: &Path) -> Result<[u8; 32]> {
        let (manifest, digest) = files::read_manifest_receipt(directory)?;
        manifest.check(self.image_target(), manifest.identity)?;
        Ok(digest)
    }

    /// Check the selected manifest and retain the verified sparse baseline.
    /// Load native code from a private verified copy. When sharing is
    /// allowed the same engine can reuse a module with the recorded digest.
    ///
    /// Decode state from the bytes collected during verification. Linux
    /// watches the mapped baseline and stops activating a failed template
    /// until its provider reloads it. Other platforms share verified sparse
    /// bytes across instances of the same template.
    ///
    /// # Safety
    /// Native bytes must originate from the controlled local compiler and remain in trusted
    /// operator-owned storage. Checksums do not establish compiler origin.
    /// Keep state and readable baseline bytes unchanged for every returned template and
    /// instance. Read-only permissions alone cannot guarantee this.
    /// On Linux, loss of whole baseline backing pages is a supported failure only through
    /// watched reads, which mark the template storage-failed. Such data is invalid and must
    /// not be used for capture or further activation. Partial-page truncation and byte
    /// overwrites remain forbidden, as do native-code and state-file mutation.
    #[tracing::instrument(name = "template_load", skip_all)]
    pub unsafe fn restore_image(
        &self,
        directory: &Path,
        selection: ImageSelection<'_>,
        prefetch: &[ReadAhead],
    ) -> Result<RestoredImage> {
        // SAFETY: the caller supplies the compiler and storage guarantees for this mapping.
        unsafe { self.image_reader().restore(directory, selection, prefetch) }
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
    pub(in crate::wasm_sandbox::image) unsafe fn decode(
        &self,
        bytes: &[u8],
        expected: PreparedIdentity,
        base: Option<&RestoredImage>,
    ) -> Result<PreparedTemplate> {
        let prepared: PreparedTemplateData = postcard::from_bytes(bytes)?;
        prepared.manifest.check(self.target, expected)?;
        let base = matching_base(&prepared.manifest, base)?;
        prepared.verify_payloads()?;
        let state = postcard::from_bytes(&prepared.payloads[2])?;
        self.target.contents(
            ImageStorage::Owned(prepared.payloads[1].clone()),
            base,
            &state,
        )?;
        state.filesystem(self.platform)?;
        Ok(PreparedTemplate { data: prepared })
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
        product.publish_discarded(&path)?;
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
        product.data.verify_payloads()?;
        let [native, baseline, state] = &product.data.payloads;
        let state = postcard::from_bytes(state)?;
        let image = self
            .target
            .contents(ImageStorage::Owned(baseline.clone()), base, &state)?;
        let native_hash = manifest.files[0].hash;
        let held = match base {
            Some(base) => Some(base.inner.native.clone()),
            None => self.natives.get(&native_hash),
        };
        let native = match held {
            Some(held) => held,
            None => {
                let mut copy = native::NativeCopy::new()
                    .map_err(|error| PreparedError::Engine(error.into()))?;
                copy.write_all(native)
                    .map_err(|error| PreparedError::Engine(error.into()))?;
                // SAFETY: the bytes hash to what the product's manifest records, and a
                // product comes only from this engine's own capture or its trusted builder.
                let module = unsafe { copy.deserialize(self.natives) }
                    .map_err(|error| PreparedError::Engine(error.into()))?;
                self.natives.insert(native_hash, module)?
            }
        };
        TemplateImage::restore(self.platform, native, manifest, state, image)
    }

    /// # Safety
    /// Requires the compiler provenance and immutable storage of
    /// WasmSandbox::restore_image for every mapped file.
    unsafe fn restore(
        &self,
        directory: &Path,
        selection: ImageSelection<'_>,
        prefetch: &[ReadAhead],
    ) -> Result<RestoredImage> {
        let SelectedManifest {
            manifest,
            base,
            native,
        } = selection.verify(directory, self.target)?;
        let native_hash = manifest.files[0].hash;
        let held = match base {
            Some(base) => Some(base.inner.native.clone()),
            None if native == NativeLoad::VerifyPublication => None,
            None => self.natives.get(&native_hash),
        };
        let files = files::open_verified(directory, &manifest, held.is_none())?;
        files::advise(&files, &manifest, prefetch)?;
        let state: state::State = postcard::from_bytes(files.state.bytes())?;
        let activation_prefetch =
            prefetch::WorkingSet::select(files.each(), directory, &state.prefetch)?;
        let files::Verified {
            native,
            baseline,
            state: encoded,
        } = files;
        drop(encoded);
        #[cfg(target_os = "linux")]
        // SAFETY: the provider keeps the backing immutable. The image
        // watches it for the lifetime of the mapping.
        let (baseline, layer_file) = unsafe { baseline.into_layer(directory)? };
        #[cfg(not(target_os = "linux"))]
        let baseline = ImageStorage::Owned(baseline.into_bytes());
        let image = self.target.contents(baseline, base, &state)?;
        let native = match (held, native) {
            (Some(held), _) => held,
            (None, Some(native)) => {
                let module = tracing::info_span!("template_native_deserialize")
                    .in_scope(|| {
                        // SAFETY: the caller guarantees controlled local compiler origin; the verified
                        // private copy holds exactly the payload recorded in the manifest.
                        unsafe { native.deserialize(self.natives) }
                    })
                    .map_err(|e| PreparedError::Engine(e.into()))?;
                self.natives.insert(native_hash, module)?
            }
            (None, None) => return Err(PreparedError::Invalid("native payload was not verified")),
        };
        #[cfg(target_os = "linux")]
        let layer = if image.is_layer() {
            let base_source = match base {
                Some(base) => Some(base.inner.layer_source.as_ref().ok_or(
                    PreparedError::Invalid("a base template must map its baseline"),
                )?),
                None => None,
            };
            Some(layer::from_file(layer_file, &image, base_source)?)
        } else {
            None
        };
        activation_prefetch.warm()?;
        let mut restored = TemplateImage::restore(self.platform, native, &manifest, state, image)?;
        #[cfg(target_os = "linux")]
        if let Some(layer) = layer {
            layer::attach(&mut restored.template, layer)?;
        }
        let inner = std::sync::Arc::get_mut(&mut restored.template.inner)
            .ok_or(PreparedError::Invalid("new template is already shared"))?;
        inner.activation_prefetch = Some(std::sync::Arc::new(activation_prefetch));
        Ok(restored)
    }
}
