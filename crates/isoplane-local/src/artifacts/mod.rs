//! Leased application backing. Only the installation writer can seal settings.
/// The provider outcome of preparing or handing off a local publication.
pub use isoplane_providers::artifact_manager::ArtifactError;

mod receipt;
#[cfg(unix)]
pub(crate) use receipt::ArtifactLocator;
pub use receipt::DeploymentReceipt;
#[cfg(unix)]
pub(crate) use receipt::StagedReceipt;
#[cfg(all(unix, test))]
pub(crate) use receipt::StoredInputs;
#[cfg(any(unix, feature = "development"))]
mod writer;
#[cfg(all(unix, feature = "offline-publication"))]
pub use store::offline::{offline, OfflineRelease};
#[cfg(unix)]
pub(crate) use writer::SealTarget;

#[cfg(unix)]
mod lease;
#[cfg(unix)]
pub(crate) use lease::{ArtifactLease, PendingClaim};
#[cfg(unix)]
mod pins;
#[cfg(unix)]
pub(crate) use pins::DeploymentPin;
#[cfg(all(unix, test))]
pub(crate) use writer::new_publication;
#[cfg(any(unix, feature = "development"))]
mod directory;
#[cfg(any(unix, feature = "development"))]
mod failure;
#[cfg(any(unix, feature = "development"))]
mod loader;
#[cfg(any(unix, feature = "development"))]
mod store;
#[cfg(unix)]
pub use pins::RegistrationPin;
#[cfg(unix)]
pub(crate) use pins::RegistrationPins;
#[cfg(all(unix, any(test, feature = "test-util")))]
pub(crate) use store::CollectionReport;
#[cfg(unix)]
pub(crate) use store::LocalArtifactStore;
#[cfg(unix)]
pub use store::{ArtifactRetirements, InstalledArtifacts};

#[cfg(any(unix, feature = "development"))]
mod baseline;
#[cfg(unix)]
use baseline::LocalBaselineCache;
#[cfg(feature = "development")]
pub use baseline::ProjectBaselines;

#[cfg(feature = "development")]
mod project;
#[cfg(any(unix, feature = "development"))]
pub use store::production::PreparationArtifacts;
#[cfg(feature = "development")]
pub use store::production::{project, ProjectPreparation, ProjectPublication};
#[cfg(unix)]
pub(crate) use store::production::{InstallationPreparation, InstallationTarget};

#[cfg(unix)]
mod bundles;
#[cfg(unix)]
pub use bundles::BundleError;
#[cfg(unix)]
use bundles::BundleLease;
#[cfg(unix)]
pub(crate) use bundles::{BundleInput, BundleStaging};

#[cfg(unix)]
mod release;
#[cfg(unix)]
pub use release::ReleaseApprovals;
#[cfg(unix)]
use release::RuntimeProvision;
