//! Private release staging. No application writer or serving reader owns
//! this authority.
use super::ArtifactWriter;
use crate::{
    artifacts::{
        baseline::{read_error, storage, write_error},
        loader::private,
        release::{InstalledRelease, SIGNED_BINDING},
    },
    protected,
};
use isoplane_contracts::identity::BaselineId;
use isoplane_providers::artifact_manager::{ArtifactError, Manifest, ReleaseAuthority};
use isoplane_sandbox::wasm_sandbox::{BaselineImage, WasmSandbox};
use std::{path::Path, sync::Arc};

impl ArtifactWriter<ReleaseAuthority> {
    /// # Safety
    /// The operator controls the immutable registry and release authority.
    pub(in crate::artifacts) unsafe fn offline(
        root: &Path,
        authority: ReleaseAuthority,
    ) -> Result<Self, ArtifactError> {
        let registry = protected::Directory::create(root)
            .and_then(|dir| dir.child("registry", true))
            .map_err(|_| ArtifactError::Denied)?;
        Ok(Self {
            registry,
            authority,
        })
    }

    pub(in crate::artifacts) fn installed(
        &self,
        engine: &WasmSandbox,
    ) -> Result<Option<BaselineId>, ArtifactError> {
        let _exclusive = self.lock()?;
        self.existing(&self.release(), engine, None)
    }

    pub(in crate::artifacts) async fn install(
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
        let name = super::StoredBase::release_name(&self.authority.storage_key());
        protected::Lock::acquire(
            &self.registry,
            &format!(".{name}.lock"),
            protected::LockMode::Wait,
        )
        .map_err(private)?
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
