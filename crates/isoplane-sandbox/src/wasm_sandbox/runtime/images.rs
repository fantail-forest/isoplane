//! Bind the codec to the engine for this operation only. Providers supply
//! the evidence for selection and keep any required storage alive.
use super::WasmSandbox;
use crate::wasm_sandbox::{
    image::format::ImageReader, CaptureOutput, ImageSelection, PreparedError, PreparedIdentity,
    PreparedTemplate, ReadAhead, RestoredImage,
};
use std::path::Path;

impl WasmSandbox {
    pub(in crate::wasm_sandbox) fn image_reader(&self) -> ImageReader<'_> {
        ImageReader::new(
            self.compiler_fingerprint(),
            self.stores.profile.max_memory_bytes,
            self.stores.platform_files(),
            &self.natives,
        )
    }

    /// Check a published manifest and return its content digest for local selection.
    pub fn prepared_manifest_sha256(&self, directory: &Path) -> Result<[u8; 32], PreparedError> {
        self.image_reader().manifest_sha256(directory)
    }

    /// Verify a capture for this target and the exact baseline of this layer.
    pub fn decode_capture(
        &self,
        output: &CaptureOutput,
        expected: PreparedIdentity,
        baseline: Option<&RestoredImage>,
    ) -> Result<PreparedTemplate, PreparedError> {
        // SAFETY: only VerifiedCapture::encode issues this immutable buffer.
        // Its native bytes come from the sandbox's compiled module.
        unsafe {
            self.image_reader()
                .decode(output.prepared_bytes(), expected, baseline)
        }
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
    ) -> Result<RestoredImage, PreparedError> {
        // SAFETY: the caller supplies the compiler and storage guarantees for this mapping.
        unsafe { self.image_reader().restore(directory, selection, prefetch) }
    }
}
