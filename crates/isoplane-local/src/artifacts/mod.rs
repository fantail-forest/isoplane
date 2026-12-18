//! Leased application backing. Only the installation writer can seal settings.
mod receipt;
#[cfg(all(unix, test))]
pub(crate) use receipt::StoredInputs;
pub use receipt::{ArtifactLocator, DeploymentReceipt, ReceiptError};
#[cfg(unix)]
mod writer;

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
pub use collection::{ArtifactCollection, CollectionReport};

mod loader;
mod store;
pub use store::LocalArtifactStore;

mod baseline;
pub use baseline::{BaselineLease, LocalBaselineCache, ProjectBaselines};

mod production;
mod project;
pub use production::Production;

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
pub use release::RuntimeProvision;
