//! Local storage, route publication and guest trust for Isoplane hosts.
#![forbid(unsafe_code)]

pub mod catalog;
pub mod trust;

/// Owner-only filesystem operations used by local installation and settings.
pub mod protected;
