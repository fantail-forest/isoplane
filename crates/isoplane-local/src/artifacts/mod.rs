//! Leased application backing. Only the installation writer can seal settings.
mod receipt;
#[cfg(test)]
pub(crate) use receipt::StoredInputs;
pub use receipt::{ArtifactLocator, DeploymentReceipt, ReceiptError};
#[cfg(unix)]
mod writer;
#[cfg(all(test, unix))]
pub(crate) use writer::ArtifactWriter;

mod lease;
pub use lease::ArtifactLease;
#[cfg(unix)]
mod collection;
#[cfg(unix)]
pub use collection::ArtifactCollection;

#[cfg(unix)]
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
