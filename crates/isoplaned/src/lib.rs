#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplaned/test-util cannot be shipped in a release artifact"
);

pub mod admin;
pub mod cli;
pub mod configuration;
mod control_channel;
pub mod deployment;
pub mod execution;
pub mod http;
pub mod ingress_capacity;
pub mod memory_pressure;
pub mod metrics;
pub mod node;
pub mod observation;
pub mod package;
pub use isoplane_local::trust;

pub use configuration::CommandInputs;
pub use node::Node;

/// Process-wide execution grants and release.
pub mod capacity;
