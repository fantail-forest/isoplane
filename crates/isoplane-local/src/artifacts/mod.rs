//! Leased application backing. Only the installation writer can seal settings.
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
#[cfg(unix)]
mod collection;
#[cfg(unix)]
pub use collection::CollectionReport;

mod loader;
mod store;
#[cfg(unix)]
pub use pins::RegistrationPin;
#[cfg(unix)]
pub use store::InstalledArtifacts;
pub(crate) use store::LocalArtifactStore;
#[cfg(unix)]
pub(crate) use store::RegistrationIndex;

mod baseline;
#[cfg(unix)]
use baseline::LocalBaselineCache;
pub use baseline::{BaselineLease, ProjectBaselines};

mod production;
mod project;
#[cfg(unix)]
pub(crate) use production::Production;
pub use production::{project, PreparationArtifacts, ProjectPreparation, ProjectPublication};

#[cfg(unix)]
pub(crate) use production::InstallationInput;

#[cfg(unix)]
mod bundles;
#[cfg(unix)]
pub use bundles::BundleError;
#[cfg(unix)]
pub(crate) use bundles::BundleStaging;

#[cfg(unix)]
mod release;
#[cfg(unix)]
pub(crate) use release::RuntimeProvision;
