#![forbid(unsafe_code)]

//! Shared guest encodings and the contracts between host components.
//! Only guest encodings and resource policy are linked into WebAssembly.

#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-contracts/test-util cannot be shipped in a release artifact"
);

/// Deployment declarations and resource limits shared by the toolchain and host.
pub mod config;
/// Canonical guest protocol used by the linker, validator and SDK generators.
pub mod guest;

#[cfg(feature = "host")]
/// Work submission and refusal.
pub mod dispatch;
#[cfg(feature = "host")]
/// Stable application revision and runtime instance identities.
pub mod identity;
#[cfg(feature = "host")]
/// Lazy upload and response streams. Transports stay with ingress.
pub mod streams;

#[cfg(feature = "host")]
/// Execution results independent of response delivery.
pub mod outcome;

#[cfg(feature = "host")]
/// Resource reservations for execution and initialization.
pub mod capacity;

#[cfg(feature = "host")]
/// Redacted execution telemetry and bounded intake.
pub mod observation;

#[cfg(feature = "host")]
/// Revision identity, preparation, registration and retirement.
pub mod lifecycle;
