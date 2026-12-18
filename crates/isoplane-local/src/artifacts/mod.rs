//! Leased application backing. Only the installation writer can seal settings.
/// The provider outcome of preparing or handing off a local publication.
pub use isoplane_providers::artifact_manager::ArtifactError;

mod receipt;
#[cfg(all(unix, test))]
pub(crate) use receipt::StoredInputs;
pub use receipt::{ArtifactLocator, DeploymentReceipt, ReceiptError};
#[cfg(unix)]
mod writer;
#[cfg(all(unix, feature = "offline-publication"))]
pub use writer::{offline, OfflineRelease};

#[cfg(unix)]
mod lease;
#[cfg(unix)]
pub(crate) use lease::{ArtifactLease, PendingClaim};
#[cfg(unix)]
mod pins;
#[cfg(unix)]
pub use pins::DeploymentPin;
#[cfg(all(unix, test))]
pub(crate) use writer::new_publication;
#[cfg(any(unix, feature = "development"))]
mod loader;
#[cfg(any(unix, feature = "development"))]
mod store;
#[cfg(unix)]
pub use pins::RegistrationPin;
#[cfg(any(unix, feature = "development"))]
pub(crate) use store::LocalArtifactStore;
#[cfg(unix)]
pub(crate) use store::RegistrationIndex;
#[cfg(unix)]
pub use store::{CollectionReport, InstalledArtifacts};

#[cfg(any(unix, feature = "development"))]
mod baseline;
#[cfg(any(unix, feature = "development"))]
pub use baseline::BaselineLease;
#[cfg(unix)]
use baseline::LocalBaselineCache;
#[cfg(feature = "development")]
pub use baseline::ProjectBaselines;

#[cfg(any(unix, feature = "development"))]
mod production;
#[cfg(feature = "development")]
mod project;
#[cfg(unix)]
pub(crate) use production::InstallationPreparation;
#[cfg(any(unix, feature = "development"))]
pub use production::PreparationArtifacts;
#[cfg(feature = "development")]
pub use production::{project, ProjectPreparation, ProjectPublication};

#[cfg(unix)]
pub use production::InstallationRequest;
#[cfg(unix)]
pub(crate) use production::InstallationTarget;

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
use release::RuntimeProvision;
