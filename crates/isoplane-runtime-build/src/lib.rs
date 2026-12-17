//! Offline interpreter builds and locally controlled compilation storage.
//! Native mapping is confined to the trusted cache reader.
pub mod compilation_cache;

pub mod runtime_validation;

pub mod administration;

pub mod baseline;

#[cfg(feature = "offline-publication")]
pub mod runtime_publication;

#[cfg(test)]
mod test_runtime;
