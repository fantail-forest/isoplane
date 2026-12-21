//! Local storage, route publication and guest trust for Isoplane hosts.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod catalog;
pub mod trust;

/// Owner-only filesystem operations used by local installation and settings.
pub mod protected;

/// Immutable application artifacts and private backing.
pub mod artifacts;
/// Frozen deployment settings and exact destination grants.
#[cfg(any(unix, feature = "development"))]
pub mod settings;
