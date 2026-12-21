//! Local storage, route publication and guest trust for Isoplane hosts.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod catalog;
pub mod trust;

#[cfg(any(unix, feature = "development"))]
mod protected;
#[cfg(all(unix, feature = "offline-publication"))]
pub use protected::read as read_private_file;
#[cfg(any(unix, feature = "development"))]
pub use protected::PrivateFileError;

/// Immutable application artifacts and private backing.
pub mod artifacts;
/// Frozen deployment settings and exact destination grants.
#[cfg(any(unix, feature = "development"))]
pub mod settings;
