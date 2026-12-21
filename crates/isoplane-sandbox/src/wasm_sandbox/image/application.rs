//! Mount the verified base or whole executable, then retain that base
//! through capture and restore verification.
use super::{
    capture::{CaptureBasis, CaptureOutput},
    format::PreparedIdentity,
    RestoredImage, TemplateImage,
};
use crate::wasm_sandbox::{CaptureError, GuestFiles};
use isoplane_contracts::lifecycle::PublicationCondition;

pub(in crate::wasm_sandbox) enum ApplicationSource {
    Over(RestoredImage, GuestFiles),
    #[cfg(feature = "rust-guests")]
    Whole(TemplateImage, GuestFiles),
}

impl ApplicationSource {
    pub(in crate::wasm_sandbox) fn mount(
        self,
    ) -> Result<(TemplateImage, CaptureBasis), CaptureError> {
        let (code, files, basis) = match self {
            Self::Over(base, files) => (base.template.clone(), files, CaptureBasis::Over(base)),
            #[cfg(feature = "rust-guests")]
            Self::Whole(code, files) => (code, files, CaptureBasis::Whole),
        };
        let image = code
            .with_application_files(files)
            .map_err(CaptureError::State)?;
        Ok((image, basis))
    }
}

/// Both representations come from one verified capture. Session publication
/// can keep the in-memory image even if the optional cache write fails.
pub struct ApplicationCapture {
    product: CaptureOutput,
    template: RestoredImage,
}

impl ApplicationCapture {
    /// The transport and the verified memory mapping always originate from
    /// the same sandbox capture.
    pub fn encode(
        capture: super::capture::VerifiedCapture,
        start: std::time::Instant,
        occupied_ns: u64,
        compiled: bool,
    ) -> Result<Self, CaptureError> {
        let (product, template) = capture.encode(start, occupied_ns, compiled)?;
        Ok(Self { product, template })
    }

    pub fn output(&self) -> &CaptureOutput {
        &self.product
    }

    /// Remove private output before transferring a capture for publication.
    pub fn take_statistics(
        &mut self,
    ) -> (Vec<isoplane_contracts::lifecycle::CapabilityCount>, bool) {
        let statistics = &mut self.product.initialized;
        let withheld = !statistics.logs.is_empty();
        statistics.logs.clear();
        (std::mem::take(&mut statistics.pal_calls), withheld)
    }

    /// Transfer both products to the verified image provider.
    pub fn into_parts(self) -> (CaptureOutput, RestoredImage) {
        (self.product, self.template)
    }
}

impl PreparedIdentity {
    pub(in crate::wasm_sandbox) fn bundle_digest(&self, files: &GuestFiles) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(&self.input_hash);
        hash.update(&files.content_digest());
        *hash.finalize().as_bytes()
    }
}

impl RestoredImage {
    /// Compare the verified manifest and the restored file tree with the
    /// frozen descriptor. Only the provider can verify its settings grant.
    pub fn matches_application(
        &self,
        condition: &PublicationCondition,
        base: Option<&RestoredImage>,
    ) -> bool {
        let identity = self.prepared_identity();
        !self.has_initialize()
            && base.map(|image| image.identity().0) == condition.baseline
            && condition.runtime.digest().ok() == Some(identity.runtime_profile)
            && condition.initialization == identity.initialization_hash
            && condition.bundle
                == identity.bundle_digest(self.template.inner.filesystem.application())
    }
}
