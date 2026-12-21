//! Translate installed file, prepared-image and publication failures at
//! the storage boundary. The same image can be read by several owners.
use isoplane_providers::artifact_manager::ArtifactError;
use isoplane_sandbox::wasm_sandbox::{ImageMismatch, PreparedError};
use std::io;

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

#[cfg(unix)]
use crate::protected;

#[cfg(unix)]
pub(super) fn private(error: protected::PrivateFileError) -> ArtifactError {
    match error {
        protected::PrivateFileError::Missing(_) => ArtifactError::Missing,
        protected::PrivateFileError::Protection(_) | protected::PrivateFileError::Unsupported => {
            ArtifactError::Denied
        }
        protected::PrivateFileError::Changed(_) | protected::PrivateFileError::Io { .. } => {
            ArtifactError::Unavailable
        }
    }
}
