//! The standalone host exposes operator commands through the isoplaned binary.
//! The test fixture surface is excluded from packaged builds.
#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-standalone/test-util cannot be shipped in a release artifact"
);

pub mod cli;
pub mod configuration;
mod control_channel;
pub mod deployment;
mod diagnostics;
pub mod ingress_capacity;
pub mod memory_pressure;
mod runtime_assembly;
pub use runtime_assembly::serve;
#[cfg(any(test, feature = "test-util"))]
pub use runtime_assembly::testing;
pub mod observation;
pub mod package;

pub use configuration::CommandInputs;

/// Process-wide execution grants and release.
pub mod capacity;

#[cfg(feature = "offline-publication")]
pub mod offline;
