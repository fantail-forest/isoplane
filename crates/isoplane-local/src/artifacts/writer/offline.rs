//! Private release staging. No application writer or serving reader owns
//! this authority.
use super::ArtifactWriter;
use crate::{
    artifacts::{
        baseline::{read_error, storage, write_error},
        release::{InstalledRelease, SIGNED_BINDING},
        LocalArtifactStore,
    },
    protected,
};
use isoplane_contracts::identity::BaselineId;
use isoplane_providers::artifact_manager::{
    ArtifactError, BaselinePublisher, Manifest, ReleaseAuthority,
};
use isoplane_sandbox::wasm_sandbox::{BaselineImage, CaptureOutput, RuntimeImage, WasmSandbox};
use std::{path::Path, sync::Arc};

type Offline = Arc<ArtifactWriter<ReleaseAuthority>>;

/// An offline writer bound to one release. Before starting a new build
/// the operator can confirm an earlier invocation without its compiler cache.
pub struct OfflineRelease(Offline);

impl OfflineRelease {
    /// Verify the signed binding and every payload, then confirm durability.
    /// Only an absent name permits a new build. A broken release is an error.
    pub fn installed(&self, engine: &WasmSandbox) -> Result<Option<BaselineId>, ArtifactError> {
        let _exclusive = self.0.lock()?;
        self.0.existing(&self.0.release(), engine, None)
    }

    /// Give the builder only the right to submit a signed image.
    pub fn into_publisher(self) -> impl BaselinePublisher<RuntimeImage, CaptureOutput> {
        LocalArtifactStore(self.0)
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
    let registry = protected::Directory::create(root)
        .and_then(|dir| dir.child("registry", true))
        .map_err(|_| ArtifactError::Denied)?;
    Ok(OfflineRelease(Arc::new(ArtifactWriter {
        registry,
        authority,
    })))
}

#[async_trait::async_trait]
impl BaselinePublisher<RuntimeImage, CaptureOutput> for LocalArtifactStore<Offline> {
    async fn publish_baseline(
        &self,
        manifest: Manifest,
        image: BaselineImage,
    ) -> Result<BaselineId, ArtifactError> {
        self.0.install(manifest, image).await
    }
}

impl ArtifactWriter<ReleaseAuthority> {
    async fn install(
        self: &Arc<Self>,
        manifest: Manifest,
        image: BaselineImage,
    ) -> Result<BaselineId, ArtifactError> {
        let id = manifest.verify(&self.authority)?;
        if image.product.manifest_sha256() != manifest.output() {
            return Err(ArtifactError::Corrupt);
        }
        let writer = self.clone();
        tokio::task::spawn_blocking(move || writer.commit(&manifest, image))
            .await
            .map_err(|_| ArtifactError::Unconfirmed)??;
        Ok(id)
    }

    fn commit(&self, manifest: &Manifest, image: BaselineImage) -> Result<(), ArtifactError> {
        let identity = image.baseline.identity();
        let expected = self.authority.profile();
        let engine = image.baseline.engine();
        if engine.baseline_profile(identity) != *expected {
            return Err(ArtifactError::Incompatible);
        }
        let product = image
            .product
            .decode(engine, identity, None)
            .map_err(read_error)?;
        if product.manifest_sha256().map_err(read_error)? != manifest.output() {
            return Err(ArtifactError::Corrupt);
        }
        let release = self.release();
        // Another publisher could have committed since the command checked
        // the name. Only the exact signed output can win at this point.
        let exclusive = self.lock()?;
        if self.existing(&release, engine, Some(manifest))?.is_some() {
            return Ok(());
        }
        use std::os::unix::fs::PermissionsExt;
        let pending = tempfile::Builder::new()
            .prefix(".release-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(self.registry.path())
            .map_err(storage)?;
        product
            .publish(&pending.path().join("prepared"))
            .map_err(write_error)?;
        protected::write_new(&pending.path().join(SIGNED_BINDING), &manifest.encode()?)
            .map_err(|_| ArtifactError::Storage)?;
        let (_, restored) = release.verify_at(pending.path(), engine, Some(manifest))?;
        if restored.identity() != image.baseline.restored().identity() {
            return Err(ArtifactError::Corrupt);
        }
        drop(restored);
        exclusive.verify().map_err(|_| ArtifactError::Denied)?;
        std::fs::rename(pending.path(), release.path()).map_err(storage)?;
        self.confirm(release.path())
    }

    fn release(&self) -> InstalledRelease {
        InstalledRelease::at(self.registry.path(), self.authority.clone())
    }

    /// The caller holds the name lock, including across the directory flush.
    fn existing(
        &self,
        release: &InstalledRelease,
        engine: &WasmSandbox,
        expected: Option<&Manifest>,
    ) -> Result<Option<BaselineId>, ArtifactError> {
        match std::fs::symlink_metadata(release.path()) {
            Ok(existing) if existing.is_dir() => {}
            Ok(_) => return Err(ArtifactError::Corrupt),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage(e)),
        }
        let (id, _) = release
            .verify_at(release.path(), engine, expected)
            .map_err(|error| match error {
                ArtifactError::Incompatible => ArtifactError::Conflict,
                error => error,
            })?;
        self.confirm(release.path())?;
        Ok(Some(id))
    }

    fn lock(&self) -> Result<protected::Lock, ArtifactError> {
        let name = hex::encode(self.authority.storage_key());
        protected::Lock::acquire(
            &self.registry,
            &format!(".release-{name}.lock"),
            protected::LockMode::Wait,
        )
        .map_err(super::private)?
        .ok_or(ArtifactError::Unavailable)
    }

    fn confirm(&self, release: &Path) -> Result<(), ArtifactError> {
        self.registry
            .verify()
            .and_then(|_| protected::sync_directory(release))
            .map_err(|_| ArtifactError::Unconfirmed)?;
        self.registry
            .flush()
            .map_err(|_| ArtifactError::Unconfirmed)
    }
}
