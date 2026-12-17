#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplaned/test-util cannot be shipped in a release artifact"
);

pub mod admin;
pub mod cli;
pub mod config;
pub mod deploy;
pub mod execution;
pub mod http;
pub mod metrics;
pub mod node;
pub mod observation;
pub mod preparation;
mod reclamation;
pub mod runtimes;
pub use isoplane_local::trust;

pub use config::{ConfigError, NodeConfig};
pub use node::{DeployStage, Node};
pub mod installed;

pub mod settings;

/// Process-wide execution grants and release.
pub mod capacity;
