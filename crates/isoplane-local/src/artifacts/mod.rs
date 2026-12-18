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
pub use writer::offline;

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
mod loader;
mod store;
#[cfg(unix)]
pub use pins::RegistrationPin;
pub(crate) use store::LocalArtifactStore;
#[cfg(unix)]
pub(crate) use store::RegistrationIndex;
#[cfg(unix)]
pub use store::{CollectionReport, InstalledArtifacts};

mod baseline;
#[cfg(unix)]
use baseline::LocalBaselineCache;
pub use baseline::{BaselineLease, ProjectBaselines};

mod production;
mod project;
#[cfg(unix)]
pub(crate) use production::InstallationPreparation;
pub use production::{project, PreparationArtifacts, ProjectPreparation, ProjectPublication};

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
