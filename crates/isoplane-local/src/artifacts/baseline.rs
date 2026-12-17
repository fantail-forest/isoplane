//! One creation lock per runtime identity. Installed output is immutable.
//! A project cache can be discarded only while no reader holds its entry.
use isoplane_providers::artifact_manager::ArtifactError;
use isoplane_runtime_build::{
    baseline::{BaselineBuildError, BaselinePreparation},
    compilation_cache::{retention::StorageLease, CompilationCache},
};
use isoplane_sandbox::wasm_sandbox::{
    image::{
        format::{ImageMismatch, PreparedError, PreparedIdentity},
        runtime::{BaselineRequest, RuntimeImage},
    },
    TemplateImage, WasmSandbox,
};
use std::{fs::File, io, path::PathBuf, sync::Arc};

/// The runtime image owns both its storage and the shared creation lock.
pub type BaselineLease = isoplane_providers::artifact_manager::BaselineLease<RuntimeImage>;

/// Keep the failing build phase for the developer. A production reader
/// sees only storage and compatibility outcomes.
#[derive(Debug, thiserror::Error)]
enum AcquisitionError {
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

#[derive(Clone)]
enum Location {
    #[cfg(unix)]
    Installation {
        registry: PathBuf,
        provision: super::RuntimeProvision,
    },
    Project(Arc<StorageLease>),
}

/// Build authority. Activation never receives a compiler or a cache miss path.
#[derive(Clone)]
pub struct LocalBaselineCache {
    engine: Arc<WasmSandbox>,
    location: Location,
}

/// A storage fault in an existing image is never a cache miss.
pub(super) fn read_error(error: PreparedError) -> ArtifactError {
    match error {
        PreparedError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
            ArtifactError::Missing
        }
        PreparedError::Incompatible(ImageMismatch::Profile(_)) => ArtifactError::Incompatible,
        _ => ArtifactError::Corrupt,
    }
}

pub(super) fn write_error(error: PreparedError) -> ArtifactError {
    match error {
        PreparedError::Io { .. } => ArtifactError::Storage,
        other => read_error(other),
    }
}

pub(super) fn storage(_: io::Error) -> ArtifactError {
    ArtifactError::Storage
}

fn build_error(error: BaselineBuildError) -> ArtifactError {
    use isoplane_runtime_build::compilation_cache::CacheError;
    match error {
        BaselineBuildError::Cancelled | BaselineBuildError::Capacity => ArtifactError::Unavailable,
        BaselineBuildError::Compile(CacheError::Io(_)) => ArtifactError::Storage,
        BaselineBuildError::Compile(CacheError::Corrupt(_))
        | BaselineBuildError::Verification(_) => ArtifactError::Corrupt,
        _ => ArtifactError::Incompatible,
    }
}

/// The tuple also keys the project runtime retention lease.
pub fn identity_key(identity: &PreparedIdentity) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&identity.input_hash);
    hash.update(&identity.runtime_profile);
    hash.update(&identity.initialization_hash);
    *hash.finalize().as_bytes()
}

#[cfg(unix)]
pub(super) fn name(identity: &PreparedIdentity) -> String {
    format!("baseline-{}", hex::encode(identity_key(identity)))
}

#[derive(Clone)]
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
    /// # Safety
    /// The installation must be operator-controlled. Only trusted local
    /// builders or the verified release writer may populate the registry.
    #[cfg(unix)]
    pub unsafe fn installed(
        engine: Arc<WasmSandbox>,
        registry: &std::path::Path,
        provision: super::RuntimeProvision,
    ) -> Result<Self, ArtifactError> {
        crate::protected::directory(registry).map_err(|_| ArtifactError::Denied)?;
        Ok(Self {
            engine,
            location: Location::Installation {
                registry: registry.to_owned(),
                provision,
            },
        })
    }

    /// # Safety
    /// The private project cache must contain only output from this host's
    /// runtime compiler. Retention protects this entry through every mapping.
    pub unsafe fn project(engine: Arc<WasmSandbox>, lease: Arc<StorageLease>) -> Self {
        Self {
            engine,
            location: Location::Project(lease),
        }
    }

    pub fn key(request: &BaselineRequest) -> Result<[u8; 32], ArtifactError> {
        Ok(identity_key(
            &request
                .source
                .identity()
                .map_err(|_| ArtifactError::Corrupt)?,
        ))
    }

    fn entry(&self, identity: &PreparedIdentity) -> Entry {
        match &self.location {
            #[cfg(unix)]
            Location::Installation { registry, .. } => {
                let name = name(identity);
                Entry {
                    directory: registry.join(&name),
                    lock: registry.join(format!(".{name}.lock")),
                    receipt: Some(registry.join(format!(".{name}.sha256"))),
                }
            }
            Location::Project(lease) => {
                let _key = identity;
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
    ) -> Result<TemplateImage, ArtifactError> {
        // SAFETY: both constructors require a controlled native-code source.
        // The caller holds the entry lock through verification and transfers
        // its shared lease into the template before a reader can use it.
        unsafe {
            match digest {
                Some(digest) => {
                    self.engine
                        .restore_prepared_by_digest(&entry.directory, digest, identity)
                }
                None => self.engine.load_prepared(&entry.directory, identity, &[]),
            }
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
    ) -> Result<Option<TemplateImage>, ArtifactError> {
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

    /// Recheck the winner after taking exclusive ownership. The compiler
    /// cannot publish. Dropping the caller during a build releases authority.
    async fn create(
        &self,
        entry: &Entry,
        request: &BaselineRequest,
        identity: PreparedIdentity,
    ) -> Result<bool, AcquisitionError> {
        if self.existing(entry, identity)?.is_some() {
            return Ok(false);
        }
        if entry.present()? && entry.receipt.is_some() {
            // A rename may have succeeded before the receipt was flushed.
            // Recover that exact verified image without replaying startup.
            self.read(entry, identity, None)?;
            let digest = self
                .engine
                .prepared_manifest_sha256(&entry.directory)
                .map_err(read_error)?;
            entry.remember(&digest)?;
            return Ok(false);
        }
        let mut scratch = None;
        let compiler = match &self.location {
            #[cfg(unix)]
            Location::Installation { provision, .. } => match provision {
                super::RuntimeProvision::Local(compiler) => compiler.clone(),
                super::RuntimeProvision::Released(_) => return Err(ArtifactError::Denied.into()),
            },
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
                let cache = unsafe {
                    CompilationCache::from_trusted_directory(directory.path().to_owned())
                }
                .map_err(|error| {
                    tracing::warn!(%error, "cannot create runtime compilation scratch");
                    ArtifactError::Storage
                })?;
                scratch = Some(directory);
                cache
            }
        };
        let built = BaselinePreparation::new(&compiler)
            .build(request.clone())
            .await?;
        if built.baseline.identity() != identity {
            return Err(ArtifactError::Corrupt.into());
        }
        let compiled = built.product.initialized.compiled;
        let product = built
            .product
            .decode(&self.engine, identity, None)
            .map_err(read_error)?;
        drop(built);
        drop(compiler);
        if let Some(directory) = scratch {
            if let Err(error) = directory.close() {
                tracing::warn!(%error,"runtime compiler scratch cleanup failed");
            }
        }
        product.publish(&entry.directory).map_err(write_error)?;
        let digest = self
            .engine
            .prepared_manifest_sha256(&entry.directory)
            .map_err(read_error)?;
        self.read(entry, identity, Some(digest))?;
        entry.remember(&digest)?;
        Ok(compiled)
    }

    /// Return only a verified shared lease. A competing producer may
    /// already have switched to a long-lived shared reader, so never wait
    /// for an exclusive lock after observing a miss.
    pub async fn acquire(&self, request: BaselineRequest) -> Result<BaselineLease, ArtifactError> {
        self.acquire_with_diagnostics(request)
            .await
            .map_err(Into::into)
    }

    async fn acquire_with_diagnostics(
        &self,
        request: BaselineRequest,
    ) -> Result<BaselineLease, AcquisitionError> {
        #[cfg(unix)]
        if let Location::Installation {
            registry,
            provision: super::RuntimeProvision::Released(policy),
        } = &self.location
        {
            return Ok(
                super::release::InstalledRelease::at(registry, policy.clone())
                    .acquire(self.engine.clone(), request)
                    .await?,
            );
        }
        request
            .source
            .check_engine(&self.engine)
            .map_err(|_| ArtifactError::Incompatible)?;
        let identity = request
            .source
            .identity()
            .map_err(|_| ArtifactError::Corrupt)?;
        let entry = self.entry(&identity);
        let mut compiled = false;
        loop {
            let read = self.clone();
            let path = entry.clone();
            let verified = tokio::task::spawn_blocking(move || {
                let file = path.open()?;
                fs4::FileExt::lock_shared(&file).map_err(storage)?;
                if !path.current(&file)? {
                    return Ok(None);
                }
                read.existing(&path, identity).map(|hit| Some((file, hit)))
            })
            .await
            .map_err(|_| ArtifactError::Unavailable)??;
            let Some((shared, hit)) = verified else {
                continue;
            };
            if let Some(mut template) = hit {
                template.retain_storage(Arc::new(shared));
                match &self.location {
                    Location::Project(lease) => template.retain_storage(lease.clone()),
                    #[cfg(unix)]
                    Location::Installation { .. } => {}
                }
                let image = RuntimeImage::loaded(self.engine.clone(), template, &request)
                    .map_err(|_| ArtifactError::Corrupt)?;
                return Ok(BaselineLease { image, compiled });
            }
            let damaged = entry.receipt.is_none() && entry.present()?;
            drop(shared);
            let exclusive = entry.open()?;
            match fs4::FileExt::try_lock(&exclusive) {
                Ok(()) => {}
                Err(fs4::TryLockError::WouldBlock) => {
                    // A long-lived reader of a damaged disposable entry
                    // must not turn repair into an unbounded busy loop.
                    if damaged {
                        return Err(ArtifactError::Unavailable.into());
                    }
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(fs4::TryLockError::Error(error)) => return Err(storage(error).into()),
            }
            if !entry.current(&exclusive)? {
                continue;
            }
            compiled |= self.create(&entry, &request, identity).await?;
        }
    }
}

mod projects;
pub use projects::ProjectBaselines;

#[cfg(all(test, unix))]
mod tests;
