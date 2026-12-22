use super::CacheError;
use anyhow::Context;

/// New native artifacts and lease directories use the same private mode.
/// Opening an existing directory still requires the caller's ownership check.
pub(super) fn create_directory(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Where one template's two artifact files live.
#[derive(Debug, Clone)]
pub struct ArtifactPaths {
    /// Encoded compiler inputs and the digest of the native module.
    pub meta: std::path::PathBuf,
    /// Native module mapped by the sandbox loader.
    pub cwasm: std::path::PathBuf,
}

impl ArtifactPaths {
    /// Both files use the same content and engine key.
    pub fn new(dir: &std::path::Path, key: &str) -> Self {
        ArtifactPaths {
            meta: dir.join(format!("{key}.meta")),
            cwasm: dir.join(format!("{key}.cwasm")),
        }
    }
}

/// Write to a temporary name and rename, so a reader that maps the file sees
/// the whole file or no file. A half-written `.cwasm` faults inside guest code
/// rather than failing to load.
pub(super) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), CacheError> {
    use std::io::Write;
    if matches_existing_artifact(path, bytes)? {
        return Ok(());
    }
    let parent = path
        .parent()
        .context("compiled artifact has no parent directory")
        .map_err(CacheError::Io)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating private artifact file in {}", parent.display()))
        .map_err(CacheError::Io)?;
    temporary
        .write_all(bytes)
        .with_context(|| format!("writing artifact {}", path.display()))
        .map_err(CacheError::Io)?;
    match publish_staged_artifact(temporary.into_temp_path(), path) {
        Ok(()) => {}
        Err(error) => {
            // Windows can also report access denied when another writer's
            // winner has already been mapped by a reader.
            if matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
            ) && matches_existing_artifact(path, bytes)?
            {
                return Ok(());
            }
            return Err(error)
                .with_context(|| format!("publishing artifact {}", path.display()))
                .map_err(CacheError::Io);
        }
    }
    Ok(())
}

/// Publishes a staged artifact without replacing an existing destination.
/// Returns a filesystem error if publication fails, including when the destination exists.
fn publish_staged_artifact(
    temporary: tempfile::TempPath,
    path: &std::path::Path,
) -> std::io::Result<()> {
    publish_noclobber(temporary, path, |temporary, path| {
        temporary.persist_noclobber(path)
    })
}

/// Give `temporary` the name `path` unless something already has it, which
/// fails with `AlreadyExists`. Apple's SMB and NFS clients reject the
/// exclusive rename; NFS still supports hard links, which also refuse an
/// existing name.
fn publish_noclobber(
    temporary: tempfile::TempPath,
    path: &std::path::Path,
    rename_noclobber: impl FnOnce(
        tempfile::TempPath,
        &std::path::Path,
    ) -> std::result::Result<(), tempfile::PathPersistError>,
) -> std::io::Result<()> {
    match rename_noclobber(temporary, path) {
        Ok(()) => Ok(()),
        Err(error) if exclusive_rename_unsupported(&error.error) => {
            std::fs::hard_link(&error.path, path)?;
            if let Err(cleanup) = error.path.close() {
                // The artifact is already published under its final name; the
                // stray temporary name costs only space.
                tracing::warn!(
                    artifact = %path.display(),
                    error = %cleanup,
                    "published artifact left its temporary name behind"
                );
            }
            Ok(())
        }
        Err(error) => Err(error.error),
    }
}

fn exclusive_rename_unsupported(error: &std::io::Error) -> bool {
    // std maps EOPNOTSUPP to `Unsupported` but not Apple's distinct ENOTSUP.
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOTSUP) {
        return true;
    }
    error.kind() == std::io::ErrorKind::Unsupported
}

fn matches_existing_artifact(path: &std::path::Path, bytes: &[u8]) -> Result<bool, CacheError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("opening artifact {}", path.display()))
                .map_err(CacheError::Io)
        }
    };
    let digest = blake3::Hasher::new()
        .update_reader(file)
        .with_context(|| format!("reading existing artifact {}", path.display()))
        .map_err(CacheError::Io)?
        .finalize();
    if digest != blake3::hash(bytes) {
        return Err(CacheError::Corrupt(anyhow::anyhow!(
            "existing compiled artifact {} has different contents",
            path.display()
        )));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn unsupported_exclusive_rename(
        temporary: tempfile::TempPath,
        _path: &std::path::Path,
    ) -> std::result::Result<(), tempfile::PathPersistError> {
        #[cfg(unix)]
        let error = std::io::Error::from_raw_os_error(libc::ENOTSUP);
        #[cfg(not(unix))]
        let error = std::io::Error::from(std::io::ErrorKind::Unsupported);
        Err(tempfile::PathPersistError {
            error,
            path: temporary,
        })
    }

    fn temporary_holding(directory: &std::path::Path, bytes: &[u8]) -> tempfile::TempPath {
        let mut file = tempfile::NamedTempFile::new_in(directory).expect("create temporary file");
        file.write_all(bytes).expect("write temporary file");
        file.into_temp_path()
    }

    #[test]
    fn without_exclusive_rename_publication_links_and_never_replaces_an_artifact() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("artifact.meta");

        let first = temporary_holding(directory.path(), b"first");
        let first_name = first.to_path_buf();
        publish_noclobber(first, &path, unsupported_exclusive_rename).expect("publish first");
        assert_eq!(std::fs::read(&path).expect("read artifact"), b"first");
        assert!(!first_name.exists(), "temporary name should be removed");

        let second = temporary_holding(directory.path(), b"second");
        let error = publish_noclobber(second, &path, unsupported_exclusive_rename)
            .expect_err("an existing artifact must not be replaced");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).expect("read artifact"), b"first");
    }
}
