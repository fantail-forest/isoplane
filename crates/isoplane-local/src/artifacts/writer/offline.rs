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
use isoplane_sandbox::wasm_sandbox::image::{
    capture::CaptureOutput,
    runtime::{BaselineImage, RuntimeImage},
};
use std::{path::Path, sync::Arc};

type Offline = Arc<ArtifactWriter<ReleaseAuthority>>;

impl LocalArtifactStore {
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
    ) -> Result<impl BaselinePublisher<RuntimeImage, CaptureOutput>, ArtifactError> {
        let registry = protected::Directory::create(root)
            .and_then(|dir| dir.child("registry", true))
            .map_err(|_| ArtifactError::Denied)?;
        Ok(LocalArtifactStore(Arc::new(ArtifactWriter {
            registry,
            authority,
        })))
    }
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
        let release = InstalledRelease::at(self.registry.path(), self.authority.clone());
        // Only other offline issuers compete for this fixed name. No
        // deployment lock is needed and readers never observe a partial.
        let exclusive = self.lock()?;
        match std::fs::symlink_metadata(release.path()) {
            Ok(existing) if existing.is_dir() => {
                // Never replace a winner. A retry must re-verify the exact
                // contents and complete the parent flush before succeeding.
                release
                    .verify_at(release.path(), engine, manifest)
                    .map_err(|error| match error {
                        ArtifactError::Incompatible => ArtifactError::Conflict,
                        error => error,
                    })?;
                return self.confirm(release.path());
            }
            Ok(_) => return Err(ArtifactError::Corrupt),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage(e)),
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
        let restored = release.verify_at(pending.path(), engine, manifest)?;
        if restored.identity() != image.baseline.template().identity() {
            return Err(ArtifactError::Corrupt);
        }
        drop(restored);
        exclusive.verify().map_err(|_| ArtifactError::Denied)?;
        std::fs::rename(pending.path(), release.path()).map_err(storage)?;
        self.confirm(release.path())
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
