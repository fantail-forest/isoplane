//! Local cache creation. A shared reader can observe only a verified
//! winner. The exclusive creator rechecks both the receipt and backing.
use super::{BaselineLease, LocalBaselineCache, Location};
use crate::artifacts::failure::{read_error, storage, write_error};
use isoplane_providers::artifact_manager::ArtifactError;
use isoplane_runtime_build::baseline::{
    BaselineBuildError, BaselineImage, BaselinePreparation, NativeStorage,
};
use isoplane_sandbox::wasm_sandbox::{
    BaselineRequest, ImageSelection, PreparedError, PreparedIdentity, RestoredImage, RuntimeImage,
};
use std::{fs::File, io, path::PathBuf, sync::Arc};

/// Keep the failing build phase for the developer. A production reader
/// sees only storage and compatibility outcomes.
#[derive(Debug, thiserror::Error)]
pub(super) enum AcquisitionError {
    #[error(transparent)]
    Read(#[from] ArtifactError),
    #[error(transparent)]
    Build(#[from] BaselineBuildError),
}

impl From<AcquisitionError> for ArtifactError {
    fn from(e: AcquisitionError) -> Self {
        match e {
            AcquisitionError::Read(e) => e,
            AcquisitionError::Build(e) => build_error(e),
        }
    }
}

fn build_error(error: BaselineBuildError) -> ArtifactError {
    use isoplane_runtime_build::baseline::CacheError;
    use isoplane_sandbox::wasm_sandbox::{CaptureError, SandboxStartError};
    match error {
        BaselineBuildError::Cancelled
        | BaselineBuildError::Capacity
        | BaselineBuildError::Initialization(CaptureError::Engine(SandboxStartError::Platform {
            ..
        })) => ArtifactError::Unavailable,
        BaselineBuildError::Compile(CacheError::Io(_)) => ArtifactError::Storage,
        BaselineBuildError::Compile(CacheError::Corrupt(_))
        | BaselineBuildError::Verification(_) => ArtifactError::Corrupt,
        _ => ArtifactError::Incompatible,
    }
}

enum Access {
    Ready(RestoredImage),
    Retry,
    Create(Box<Creation>),
}

/// Only the caller holding this identity's exclusive lease can publish.
struct Creation {
    cache: LocalBaselineCache,
    entry: Entry,
    identity: PreparedIdentity,
    compiler: NativeStorage,
    scratch: Option<tempfile::TempDir>,
    _exclusive: File,
}

struct Entry {
    directory: PathBuf,
    lock: PathBuf,
    /// Installed baselines keep a durable receipt outside the payload tree.
    /// Losing even the entire tree cannot turn a referenced image into a miss.
    receipt: Option<PathBuf>,
}

impl Entry {
    fn open(&self) -> Result<File, ArtifactError> {
        let mut options = File::options();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(&self.lock).map_err(storage)?;
        if !lock.metadata().map_err(storage)?.is_file() {
            return Err(ArtifactError::Corrupt);
        }
        Ok(lock)
    }

    fn current(&self, lock: &File) -> Result<bool, ArtifactError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = lock.metadata().map_err(storage)?;
            match std::fs::symlink_metadata(&self.lock) {
                Ok(path) => Ok(held.dev() == path.dev() && held.ino() == path.ino()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(storage(error)),
            }
        }
        #[cfg(not(unix))]
        {
            // The project retention lease excludes directory removal, and
            // Windows denies replacing the opened lock file.
            Ok(lock.metadata().map_err(storage)?.is_file())
        }
    }

    fn receipt(&self) -> Result<Option<[u8; 32]>, ArtifactError> {
        let Some(path) = &self.receipt else {
            return Ok(None);
        };
        match crate::protected::read(path, 33) {
            Ok(bytes) => bytes
                .try_into()
                .map(Some)
                .map_err(|_| ArtifactError::Corrupt),
            Err(crate::protected::PrivateFileError::Missing(_)) => Ok(None),
            Err(_) => Err(ArtifactError::Corrupt),
        }
    }

    fn remember(&self, digest: &[u8; 32]) -> Result<(), ArtifactError> {
        let Some(path) = &self.receipt else {
            return Ok(());
        };
        crate::protected::write_new(path, digest).map_err(|_| ArtifactError::Storage)
    }

    /// Even loss of the independent receipt cannot authorize replacing
    /// a base still named by a local application. Inspect owned links
    /// under the creation lock, never customer-supplied paths.
    #[cfg(unix)]
    fn referenced(&self) -> Result<bool, ArtifactError> {
        let Some(path) = &self.receipt else {
            return Ok(false);
        };
        let root = path.parent().ok_or(ArtifactError::Storage)?;
        let expected = self
            .directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(ArtifactError::Corrupt)?;
        for entry in std::fs::read_dir(root).map_err(storage)? {
            let entry = entry.map_err(storage)?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("artifact-"))
                || !entry.file_type().map_err(storage)?.is_dir()
            {
                continue;
            }
            match crate::protected::read(&entry.path().join("baseline"), expected.len() + 1) {
                Ok(name) if name == expected.as_bytes() => return Ok(true),
                Ok(_) | Err(crate::protected::PrivateFileError::Missing(_)) => {}
                Err(_) => return Err(ArtifactError::Corrupt),
            }
        }
        Ok(false)
    }

    fn present(&self) -> Result<bool, ArtifactError> {
        match std::fs::symlink_metadata(&self.directory) {
            Ok(meta) if meta.is_dir() => Ok(true),
            Ok(_) => Err(ArtifactError::Corrupt),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(storage(error)),
        }
    }
}

impl LocalBaselineCache {
    fn entry(&self, _identity: &PreparedIdentity) -> Entry {
        match &self.location {
            #[cfg(unix)]
            Location::Installation { registry, .. } => {
                let name = crate::artifacts::receipt::StoredBase::local_name(&_identity.digest());
                Entry {
                    directory: registry.join(&name),
                    lock: registry.join(format!(".{name}.lock")),
                    receipt: Some(registry.join(format!(".{name}.sha256"))),
                }
            }
            #[cfg(feature = "development")]
            Location::Project(lease) => {
                let root = lease.directory();
                Entry {
                    directory: root.join("baseline"),
                    lock: root.join("baseline.lock"),
                    receipt: None,
                }
            }
        }
    }

    fn read(
        &self,
        entry: &Entry,
        identity: PreparedIdentity,
        digest: Option<[u8; 32]>,
    ) -> Result<RestoredImage, ArtifactError> {
        // SAFETY: both constructors require a controlled native-code source.
        // The caller holds the entry lock through verification and transfers
        // its shared lease into the template before a reader can use it.
        unsafe {
            let selection = match digest {
                Some(manifest_sha256) => ImageSelection::Baseline {
                    manifest_sha256,
                    identity,
                },
                None => ImageSelection::Inputs {
                    identity,
                    base: None,
                },
            };
            self.engine.restore_image(&entry.directory, selection, &[])
        }
        .map_err(|error| match error {
            PreparedError::Io { ref source, .. }
                if entry.receipt.is_none() && source.kind() != io::ErrorKind::NotFound =>
            {
                ArtifactError::Storage
            }
            error => read_error(error),
        })
    }

    fn existing(
        &self,
        entry: &Entry,
        identity: PreparedIdentity,
    ) -> Result<Option<RestoredImage>, ArtifactError> {
        let receipt = entry.receipt()?;
        if receipt.is_some() {
            if !entry.present()? {
                return Err(ArtifactError::Missing);
            }
            return self.read(entry, identity, receipt).map(Some);
        }
        #[cfg(unix)]
        if entry.referenced()? {
            return Err(ArtifactError::Missing);
        }
        if !entry.present()? || entry.receipt.is_some() {
            return Ok(None);
        }
        match self.read(entry, identity, None) {
            Ok(template) => Ok(Some(template)),
            Err(ArtifactError::Missing | ArtifactError::Corrupt | ArtifactError::Incompatible) => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// A writer may need this same pool to compile or finish publishing.
    /// Never hold a worker waiting for another owner to release the file.
    fn inspect(self, identity: PreparedIdentity) -> Result<Access, ArtifactError> {
        let entry = self.entry(&identity);
        let shared = entry.open()?;
        match fs4::FileExt::try_lock_shared(&shared) {
            Ok(()) if entry.current(&shared)? => {}
            Ok(()) | Err(fs4::TryLockError::WouldBlock) => return Ok(Access::Retry),
            Err(fs4::TryLockError::Error(error)) => return Err(storage(error)),
        }
        if let Some(mut template) = self.existing(&entry, identity)? {
            template.retain_storage(Arc::new(shared));
            match self.location {
                #[cfg(feature = "development")]
                Location::Project(lease) => template.retain_storage(lease),
                #[cfg(unix)]
                Location::Installation { .. } => {}
            }
            return Ok(Access::Ready(template));
        }
        let damaged = entry.receipt.is_none() && entry.present()?;
        drop(shared);

        let exclusive = entry.open()?;
        match fs4::FileExt::try_lock(&exclusive) {
            Ok(()) if entry.current(&exclusive)? => {}
            // A live mapping can prevent repair of a disposable entry indefinitely.
            Err(fs4::TryLockError::WouldBlock) if damaged => {
                return Err(ArtifactError::Unavailable)
            }
            Ok(()) | Err(fs4::TryLockError::WouldBlock) => return Ok(Access::Retry),
            Err(fs4::TryLockError::Error(error)) => return Err(storage(error)),
        }
        if self.existing(&entry, identity)?.is_some() {
            return Ok(Access::Retry);
        }
        if entry.receipt.is_some() && entry.present()? {
            // A rename may have succeeded before the receipt was flushed.
            // Recover that exact verified image without replaying startup.
            let digest = self.read(&entry, identity, None)?.manifest_sha256()?;
            entry.remember(&digest)?;
            return Ok(Access::Retry);
        }
        let creation = Creation::begin(self, entry, identity, exclusive)?;
        Ok(Access::Create(Box::new(creation)))
    }

    pub(super) async fn acquire_with_diagnostics(
        &self,
        request: BaselineRequest,
    ) -> Result<BaselineLease, AcquisitionError> {
        let identity = request
            .source
            .check_engine(&self.engine)
            .map_err(|_| ArtifactError::Incompatible)?;
        let mut compiled = false;
        loop {
            let cache = self.clone();
            let access = tokio::task::spawn_blocking(move || cache.inspect(identity))
                .await
                .map_err(|_| ArtifactError::Unavailable)??;
            match access {
                Access::Ready(template) => {
                    let image = RuntimeImage::loaded(self.engine.clone(), template, &request)
                        .map_err(|_| ArtifactError::Corrupt)?;
                    return Ok(BaselineLease { image, compiled });
                }
                // An OS file lock has no asynchronous notification. Back off
                // between attempts without imposing a deadline on the builder.
                Access::Retry => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                Access::Create(creation) => {
                    let built = BaselinePreparation::new(&creation.compiler)
                        .build(request.clone())
                        .await?;
                    let cancelled = tokio_util::sync::CancellationToken::new();
                    let _abandon = cancelled.clone().drop_guard();
                    compiled |=
                        tokio::task::spawn_blocking(move || creation.publish(built, cancelled))
                            .await
                            .map_err(|_| ArtifactError::Unavailable)??;
                }
            }
        }
    }
}

impl Creation {
    fn begin(
        cache: LocalBaselineCache,
        entry: Entry,
        identity: PreparedIdentity,
        exclusive: File,
    ) -> Result<Self, ArtifactError> {
        let (compiler, scratch): (NativeStorage, Option<tempfile::TempDir>) = match &cache.location
        {
            #[cfg(unix)]
            Location::Installation { provision, .. } => match provision {
                #[cfg(feature = "local-build")]
                crate::artifacts::RuntimeProvision::Local(compiler) => (compiler.clone(), None),
                crate::artifacts::RuntimeProvision::Released(_) => {
                    return Err(ArtifactError::Denied)
                }
            },
            #[cfg(feature = "development")]
            Location::Project(lease) => {
                if entry.present()? {
                    tracing::warn!(path=%entry.directory.display(),"retiring an invalid disposable runtime baseline");
                    std::fs::remove_dir_all(&entry.directory).map_err(storage)?;
                }
                let mut builder = tempfile::Builder::new();
                builder.prefix("compiler-");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(std::fs::Permissions::from_mode(0o700));
                }
                let directory = builder.tempdir_in(lease.directory()).map_err(storage)?;
                // SAFETY: the new temporary directory is private and empty.
                // Only BaselinePreparation's compiler can write native code.
                let cache =
                    unsafe { NativeStorage::from_trusted_directory(directory.path().to_owned()) }
                        .map_err(|error| {
                        tracing::warn!(%error, "cannot create runtime compilation scratch");
                        ArtifactError::Storage
                    })?;
                (cache, Some(directory))
            }
        };
        Ok(Self {
            cache,
            entry,
            identity,
            compiler,
            scratch,
            _exclusive: exclusive,
        })
    }

    /// Until publication starts a cancelled acquisition can abandon its
    /// private build. Once visible, finish verification and the receipt.
    fn publish(
        self,
        built: BaselineImage,
        cancelled: tokio_util::sync::CancellationToken,
    ) -> Result<bool, AcquisitionError> {
        if built.baseline.identity() != self.identity {
            return Err(ArtifactError::Corrupt.into());
        }
        let compiled = built.product.initialized.compiled;
        let product = self
            .cache
            .engine
            .decode_capture(&built.product, self.identity, None)
            .map_err(read_error)?;
        drop(built);
        drop(self.compiler);
        if let Some(directory) = self.scratch {
            if let Err(error) = directory.close() {
                tracing::warn!(%error,"runtime compiler scratch cleanup failed");
            }
        }
        let digest = product.manifest_sha256().map_err(read_error)?;
        if cancelled.is_cancelled() {
            return Err(BaselineBuildError::Cancelled.into());
        }
        product
            .publish(&self.entry.directory)
            .map_err(write_error)?;
        self.cache.read(&self.entry, self.identity, Some(digest))?;
        self.entry.remember(&digest)?;
        Ok(compiled)
    }
}

#[cfg(all(test, unix))]
mod tests;
