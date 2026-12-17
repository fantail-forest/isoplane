//! Optional development reuse. A disposable layer can be repaired only
//! under exclusive ownership and never supplies an installation receipt.
use super::baseline::{identity_key, read_error, storage};
use isoplane_providers::artifact_manager::ArtifactError;
use isoplane_runtime_build::compilation_cache::retention::{
    Retention, StorageKey, StorageLease, PROJECT_CACHE_BYTES,
};
use isoplane_sandbox::wasm_sandbox::{
    image::{
        application::ApplicationPlan,
        format::{PreparedError, PreparedIdentity, PreparedTemplate},
    },
    TemplateImage,
};
use std::{fs::File, io, path::PathBuf, sync::Arc};

pub(super) struct ProjectLayers {
    lease: Arc<StorageLease>,
    directory: PathBuf,
    identity: PreparedIdentity,
}

impl ProjectLayers {
    pub(super) fn reserve(root: &std::path::Path) -> Result<Arc<StorageLease>, ArtifactError> {
        if !root.is_absolute() || root.parent().is_none() {
            return Err(ArtifactError::Denied);
        }
        let storage = Retention::new(root.to_owned(), PROJECT_CACHE_BYTES)
            .map_err(|_| ArtifactError::Storage)?;
        let key = StorageKey(blake3::derive_key(
            "isoplane local application layers v1",
            &[],
        ));
        Ok(Arc::new(
            storage.lease(key).map_err(|_| ArtifactError::Storage)?,
        ))
    }

    /// # Safety
    /// The lease belongs to the private project cache of the invoking
    /// user. No project input can supply a native payload.
    pub(super) unsafe fn new(lease: Arc<StorageLease>, identity: PreparedIdentity) -> Self {
        let directory = lease.directory().join(hex::encode(identity_key(&identity)));
        Self {
            lease,
            directory,
            identity,
        }
    }

    fn lock(&self, name: &str) -> Result<File, ArtifactError> {
        let path = self.lease.directory().join(format!(".{name}.lock"));
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        options.open(path).map_err(storage)
    }

    fn current(&self) -> Result<File, ArtifactError> {
        self.lock(&hex::encode(identity_key(&self.identity)))
    }

    fn available(&self) -> Result<bool, ArtifactError> {
        match std::fs::symlink_metadata(&self.directory) {
            Ok(meta) if meta.is_dir() => Ok(true),
            Ok(_) => Err(ArtifactError::Corrupt),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(storage(error)),
        }
    }

    fn decode(&self, plan: &ApplicationPlan) -> Result<Option<TemplateImage>, ArtifactError> {
        if !self.available()? {
            return Ok(None);
        }
        let base = plan.base.baseline().ok_or(ArtifactError::Incompatible)?;
        // SAFETY: new requires a private compiler-owned directory. The
        // caller holds the layer lock throughout decode and pins it on hit.
        let result = unsafe {
            plan.base
                .sandbox()
                .load_prepared_over(base, &self.directory, self.identity, &[])
        };
        match result {
            Ok(template) => Ok(Some(template)),
            Err(PreparedError::Io { source, .. }) if source.kind() != io::ErrorKind::NotFound => {
                Err(storage(source))
            }
            Err(error) => {
                tracing::warn!(%error,"invalid development layer");
                Ok(None)
            }
        }
    }

    pub(super) fn load(
        &self,
        plan: &ApplicationPlan,
    ) -> Result<Option<(TemplateImage, [u8; 32])>, ArtifactError> {
        let lock = self.current()?;
        fs4::FileExt::lock_shared(&lock).map_err(storage)?;
        if let Some(mut template) = self.decode(plan)? {
            let digest = plan
                .base
                .sandbox()
                .prepared_manifest_sha256(&self.directory)
                .map_err(read_error)?;
            template.retain_storage(Arc::new(lock));
            self.collect();
            tracing::info!(path=%self.directory.display(), "reusing the prepared application");
            return Ok(Some((template, digest)));
        }
        if !self.available()? {
            return Ok(None);
        }
        drop(lock);
        let lock = self.current()?;
        match fs4::FileExt::try_lock(&lock) {
            Ok(()) => {
                if self.decode(plan)?.is_none() && self.available()? {
                    std::fs::remove_dir_all(&self.directory).map_err(storage)?;
                }
            }
            Err(fs4::TryLockError::WouldBlock) => {}
            Err(fs4::TryLockError::Error(error)) => return Err(storage(error)),
        }
        Ok(None)
    }

    pub(super) fn pin(&self, template: &mut TemplateImage) {
        template.retain_storage(self.lease.clone());
    }

    /// The in-memory capture is already verified. Failure to persist a
    /// private cache entry costs reuse only.
    pub(super) fn keep(&self, product: PreparedTemplate) {
        let save = || -> Result<(), ArtifactError> {
            let lock = self.current()?;
            match fs4::FileExt::try_lock(&lock) {
                Ok(()) if !self.available()? => product
                    .publish(&self.directory)
                    .map_err(super::baseline::write_error),
                Ok(()) | Err(fs4::TryLockError::WouldBlock) => Ok(()),
                Err(fs4::TryLockError::Error(error)) => Err(storage(error)),
            }
        };
        if let Err(error) = save() {
            tracing::warn!(%error,"development layer will not be reused")
        }
        self.collect();
    }

    fn collect(&self) {
        if let Err(error) = self.retire_others() {
            tracing::warn!(%error,"earlier development layers could not be collected")
        }
    }

    fn retire_others(&self) -> Result<(), ArtifactError> {
        for file in std::fs::read_dir(self.lease.directory()).map_err(storage)? {
            let file = file.map_err(storage)?;
            if self.directory == file.path() || !file.file_type().map_err(storage)?.is_dir() {
                continue;
            }
            let name = file.file_name();
            let Some(name) = name
                .to_str()
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            else {
                continue;
            };
            let lock = self.lock(name)?;
            match fs4::FileExt::try_lock(&lock) {
                Ok(()) => {
                    if let Err(error) = std::fs::remove_dir_all(file.path()) {
                        if error.kind() != io::ErrorKind::NotFound {
                            return Err(storage(error));
                        }
                    }
                }
                Err(fs4::TryLockError::WouldBlock) => {}
                Err(fs4::TryLockError::Error(error)) => return Err(storage(error)),
            }
        }
        Ok(())
    }
}
