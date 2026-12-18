//! Offline interpreter builds and locally controlled compilation storage.
//! Native mapping is confined to the trusted cache reader.
#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-runtime-build/test-util cannot be shipped in a release artifact"
);

pub mod compilation_cache;

pub mod runtime_validation;

pub mod administration;

pub mod baseline;

#[cfg(feature = "offline-publication")]
pub mod runtime_publication;

#[cfg(test)]
mod test_runtime;
