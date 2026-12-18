//! The only local store allowed to issue an offline publisher. The writer
//! remains private, and the builder never receives installation access.
use super::LocalArtifactStore;
use crate::artifacts::writer::ArtifactWriter;
use isoplane_contracts::identity::BaselineId;
use isoplane_providers::artifact_manager::{
    ArtifactError, BaselinePublisher, Manifest, ReleaseAuthority,
};
use isoplane_sandbox::wasm_sandbox::{BaselineImage, CaptureOutput, RuntimeImage, WasmSandbox};
use std::{path::Path, sync::Arc};

/// An offline writer bound to one release. Before starting a new build
/// the operator can confirm an earlier invocation without its compiler cache.
pub struct OfflineRelease {
    writer: Arc<ArtifactWriter<ReleaseAuthority>>,
}

impl OfflineRelease {
    /// Verify the signed binding and every payload, then confirm durability.
    /// Only an absent name permits a new build. A broken release is an error.
    pub fn installed(&self, engine: &WasmSandbox) -> Result<Option<BaselineId>, ArtifactError> {
        self.writer.installed(engine)
    }

    /// Give the builder only the right to submit a signed image.
    pub fn into_publisher(self) -> impl BaselinePublisher<RuntimeImage, CaptureOutput> {
        LocalArtifactStore { access: self }
    }
}

/// Issue an offline publication capability for one specific name,
/// signer, source and target. It cannot install an application.
///
/// # Safety
/// The registry is a private operator installation with immutable
/// releases. The public key is pinned by the operator and authorizes
/// the native-code producer independently of the submitted image.
pub unsafe fn offline(
    root: &Path,
    authority: ReleaseAuthority,
) -> Result<OfflineRelease, ArtifactError> {
    // SAFETY: the caller supplied a private registry and operator policy.
    let writer = unsafe { ArtifactWriter::offline(root, authority)? };
    Ok(OfflineRelease {
        writer: Arc::new(writer),
    })
}

#[async_trait::async_trait]
impl BaselinePublisher<RuntimeImage, CaptureOutput> for LocalArtifactStore<OfflineRelease> {
    async fn publish_baseline(
        &self,
        manifest: Manifest,
        image: BaselineImage,
    ) -> Result<BaselineId, ArtifactError> {
        self.access.writer.install(manifest, image).await
    }
}
