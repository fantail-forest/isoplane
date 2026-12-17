//! Host-independent execution of registered application revisions.
#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-execution/test-util cannot be shipped in a release artifact"
);

#[cfg(feature = "local-debug")]
const _: () = if let Some(artifact) = option_env!("ISOPLANE_RELEASE_ARTIFACT") {
    assert!(
        !matches!(artifact.as_bytes(), b"isoplaned"),
        "isoplane-execution/local-debug cannot be shipped in isoplaned"
    );
};

pub mod execution_engine;

#[cfg(test)]
extern crate self as isoplane_execution;
#[cfg(test)]
#[path = "../../isoplane-harness/src/fakes.rs"]
pub mod fakes;
#[cfg(test)]
mod test_events;
