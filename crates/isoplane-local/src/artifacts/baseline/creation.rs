//! Local cache creation. A shared reader can observe only a verified
//! winner. The exclusive creator rechecks both the receipt and backing.
use super::{BaselineLease, LocalBaselineCache, Location};
use crate::artifacts::{
    directory,
    failure::{read_error, storage},
    writer::write_image,
};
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

/// The same observation is made under a shared lease and again after
/// taking the creation lock. Only a disposable project may need repair.
enum EntryState {
    Ready(RestoredImage),
    Absent,
    Unrecorded,
    Damaged,
}

enum Claim {
    Read,
    Publish,
    Repair,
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
        let lock = directory::open_lock(&self.lock).map_err(storage)?;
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

    /// A writer may need this same worker pool to finish publishing.
    /// Leave contention to the async caller and recheck a replaced lock.
    fn claim(&self, claim: Claim) -> Result<Option<File>, ArtifactError> {
        let file = self.open()?;
        let result = match claim {
            Claim::Read => fs4::FileExt::try_lock_shared(&file),
            Claim::Publish | Claim::Repair => fs4::FileExt::try_lock(&file),
        };
        match result {
            Ok(()) if self.current(&file)? => Ok(Some(file)),
            // A live mapping can prevent repair indefinitely.
            Err(fs4::TryLockError::WouldBlock) if matches!(claim, Claim::Repair) => {
                Err(ArtifactError::Unavailable)
            }
            Ok(()) | Err(fs4::TryLockError::WouldBlock) => Ok(None),
            Err(fs4::TryLockError::Error(error)) => Err(storage(error)),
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
    ) -> Result<EntryState, ArtifactError> {
        if let Some(digest) = entry.receipt()? {
            if !directory::present(&entry.directory)? {
                return Err(ArtifactError::Missing);
            }
            return self
                .read(entry, identity, Some(digest))
                .map(EntryState::Ready);
        }
        #[cfg(unix)]
        if entry.referenced()? {
            return Err(ArtifactError::Missing);
        }
        if !directory::present(&entry.directory)? {
            return Ok(EntryState::Absent);
        }
        if entry.receipt.is_some() {
            return Ok(EntryState::Unrecorded);
        }
        match self.read(entry, identity, None) {
            Ok(template) => Ok(EntryState::Ready(template)),
            Err(ArtifactError::Missing | ArtifactError::Corrupt | ArtifactError::Incompatible) => {
                Ok(EntryState::Damaged)
            }
            Err(error) => Err(error),
        }
    }

    fn inspect(self, identity: PreparedIdentity) -> Result<Access, ArtifactError> {
        let entry = self.entry(&identity);
        let Some(shared) = entry.claim(Claim::Read)? else {
            return Ok(Access::Retry);
        };
        let claim = match self.existing(&entry, identity)? {
            EntryState::Ready(mut template) => {
                template.retain_storage(Arc::new(shared));
                match self.location {
                    #[cfg(feature = "development")]
                    Location::Project(lease) => template.retain_storage(lease),
                    #[cfg(unix)]
                    Location::Installation { .. } => {}
                }
                return Ok(Access::Ready(template));
            }
            EntryState::Absent | EntryState::Unrecorded => Claim::Publish,
            EntryState::Damaged => Claim::Repair,
        };
        drop(shared);
        let Some(exclusive) = entry.claim(claim)? else {
            return Ok(Access::Retry);
        };
        match self.existing(&entry, identity)? {
            EntryState::Ready(_) => return Ok(Access::Retry),
            EntryState::Unrecorded => {
                // A rename won before its receipt was flushed. Reverify and
                // record that exact image without replaying initialization.
                let digest = self.read(&entry, identity, None)?.manifest_sha256()?;
                entry.remember(&digest)?;
                return Ok(Access::Retry);
            }
            EntryState::Damaged => {
                tracing::warn!(path=%entry.directory.display(),"retiring an invalid disposable runtime baseline");
                std::fs::remove_dir_all(&entry.directory).map_err(storage)?;
            }
            EntryState::Absent => {}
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
                let directory =
                    directory::temporary(Some(lease.directory()), "compiler-").map_err(storage)?;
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
        write_image(&product, &self.entry.directory)?;
        self.cache.read(&self.entry, self.identity, Some(digest))?;
        self.entry.remember(&digest)?;
        Ok(compiled)
    }
}

#[cfg(all(test, unix))]
mod tests;
