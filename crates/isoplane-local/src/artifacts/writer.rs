//! Private publication for installations and reusable development images.
//! Only the installation writer can bind a receipt or install a release.

#[cfg(unix)]
mod installation;
#[cfg(all(unix, test))]
pub(crate) use installation::new_publication;
#[cfg(unix)]
pub(super) struct ArtifactWriter<A = installation::Producer> {
    registry: crate::protected::Directory,
    authority: A,
}

#[cfg(unix)]
pub(crate) use installation::SealTarget;

mod receipt;
pub use receipt::DeploymentReceipt;
#[cfg(all(unix, test))]
pub(crate) use receipt::StagedReceipt;
#[cfg(unix)]
pub(super) use receipt::StoredBase;
#[cfg(unix)]
pub(crate) use receipt::{ArtifactLocator, RecordedReceipt};

#[cfg(any(unix, feature = "development"))]
mod image;
#[cfg(any(unix, feature = "development"))]
pub(super) use image::write_image;
