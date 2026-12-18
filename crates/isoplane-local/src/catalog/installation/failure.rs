//! Classify a failure at the installation boundary. Only a known
//! pre-commit failure permits a fresh selection without reconciliation.
use crate::{artifacts::BundleError, catalog::RecordError, settings::SourceError};
use isoplane_providers::{
    application_metadata_source::RecordError as MetadataError, artifact_manager::ArtifactError,
};

/// Whether an installation can be retried or first requires reconciliation.
#[derive(Debug, thiserror::Error)]
pub enum InstallationError {
    /// The installation did not issue this capability.
    #[error("deployment outside the installation authority")]
    Denied,
    /// Another producer has exclusive access.
    #[error("another process owns the deployment lock")]
    Busy,
    /// The producer must correct the package or application inputs.
    #[error("invalid deployment inputs: {0}")]
    Inputs(#[source] InputError),
    /// Resolve the current pinned state before starting another attempt.
    #[error("the staged revision no longer matches its verified publication")]
    Stale,
    /// The failed operation did not commit its write.
    #[error(transparent)]
    Unavailable(#[from] InstallationStorage),
    /// Check the visible state before attempting a new write.
    #[error(transparent)]
    Unconfirmed(#[from] UnconfirmedWrite),
    /// The operator stopped the command before selection started.
    #[error("deployment cancelled before selection")]
    Cancelled,
}

/// A storage or worker failure before the affected operation committed.
#[derive(Debug, thiserror::Error)]
pub enum InstallationStorage {
    /// The configured compiler directory could not be opened.
    #[error("opening the local runtime cache: {0}")]
    #[cfg(feature = "local-build")]
    RuntimeCache(#[source] isoplane_runtime_build::baseline::CacheError),
    /// Opening the installation or accessing an application record failed.
    #[error("deployment record: {0}")]
    Record(#[source] RecordError),
    /// The requested backing could not be acquired.
    #[error("deployment artifact: {0}")]
    Artifact(#[source] ArtifactError),
    /// A storage task stopped before completing staging.
    #[error("deployment storage unavailable")]
    Worker,
}

/// The producer cannot assume that the previous selection is still current.
#[derive(Debug, thiserror::Error)]
pub enum UnconfirmedWrite {
    /// The new receipt is visible but its directory flush failed.
    #[error("offline selection visible with unconfirmed durability: {0}")]
    Visible(#[source] RecordError),
    /// The worker stopped after receiving selection authority.
    #[error("offline selection worker stopped without a result")]
    Interrupted,
    /// An artifact may already be published.
    #[error("deployment artifact: {0}")]
    Artifact(#[source] ArtifactError),
}

/// The producer can report an invalid input without printing the package,
/// the private settings or the selection itself.
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    /// The package could not be staged under this installation.
    #[error("staging the application package: {0}")]
    Package(#[source] BundleError),
    /// The application settings could not be frozen.
    #[error("freezing application settings: {0}")]
    Settings(#[source] SourceError),
    /// The encoded record exceeds the installation limit.
    #[error("installed application record exceeds one MiB")]
    SelectionSize,
}

impl From<SourceError> for InstallationError {
    fn from(error: SourceError) -> Self {
        Self::Inputs(InputError::Settings(error))
    }
}

impl From<BundleError> for InstallationError {
    fn from(error: BundleError) -> Self {
        match error {
            BundleError::Denied => Self::Denied,
            BundleError::Conflict => Self::Stale,
            other => Self::Inputs(InputError::Package(other)),
        }
    }
}

impl From<MetadataError> for InstallationError {
    fn from(error: MetadataError) -> Self {
        Self::from(ArtifactError::from(error))
    }
}

impl From<ArtifactError> for InstallationError {
    fn from(error: ArtifactError) -> Self {
        match error {
            ArtifactError::Denied => Self::Denied,
            ArtifactError::Missing | ArtifactError::Conflict => Self::Stale,
            ArtifactError::Unconfirmed => Self::Unconfirmed(UnconfirmedWrite::Artifact(error)),
            ArtifactError::Incompatible
            | ArtifactError::Corrupt
            | ArtifactError::Storage
            | ArtifactError::Unavailable => Self::Unavailable(InstallationStorage::Artifact(error)),
        }
    }
}

impl From<RecordError> for InstallationError {
    fn from(error: RecordError) -> Self {
        match error {
            RecordError::Busy(_) => Self::Busy,
            RecordError::Identity(_) => Self::Stale,
            RecordError::TooLarge(_) => Self::Inputs(InputError::SelectionSize),
            RecordError::Durability { .. } => Self::Unconfirmed(UnconfirmedWrite::Visible(error)),
            error => Self::Unavailable(InstallationStorage::Record(error)),
        }
    }
}
