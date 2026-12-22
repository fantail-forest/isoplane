//! Filesystem operations common to image writers and local caches.
//! The caller owns the claim and decides whether an absent image can be built.
use std::{io, path::Path};

pub(super) fn temporary(parent: Option<&Path>, prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    match parent {
        Some(directory) => builder.tempdir_in(directory),
        None => builder.tempdir(),
    }
}

#[cfg(any(feature = "local-build", feature = "development"))]
pub(super) fn open_lock(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Only a missing directory is an absent image. A different object or a
/// failed read must be handled by the cache owner.
#[cfg(any(feature = "local-build", feature = "development"))]
pub(super) fn present(path: &Path) -> Result<bool, super::ArtifactError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(super::ArtifactError::Corrupt),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(super::failure::storage(error)),
    }
}
