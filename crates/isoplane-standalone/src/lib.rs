//! The standalone host exposes operator commands through the isoplaned binary.
//! The test fixture surface is excluded from packaged builds.
#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-standalone/test-util cannot be shipped in a release artifact"
);

mod capacity;
mod cli;
mod configuration;
pub mod control_channel;
mod deployment;
mod diagnostics;
mod ingress_capacity;
mod memory_pressure;
mod observation;
#[cfg(feature = "offline-publication")]
mod offline;
mod package;
mod runtime_assembly;

pub use cli::run;

/// Inputs and probes for real host integration tests. Excluded from releases.
#[cfg(any(test, feature = "test-util"))]
pub mod testing {
    #[cfg(test)]
    pub(crate) use crate::runtime_assembly::testing::measured;
    pub use crate::{
        configuration::{
            ApplicationPolicy, CommandInputs, PreparationPolicy, RuntimeRelease, SandboxLimits,
        },
        deployment::{DeployError, DeployRequest, DeploymentProducer, InitializationFailure},
        observation::{init_with_limits, LocalExecutionObserver, OtlpEndpoint, TelemetryError},
        runtime_assembly::testing::StandaloneFixture,
    };
}

#[cfg(feature = "offline-publication")]
pub use offline::publish_runtime;
