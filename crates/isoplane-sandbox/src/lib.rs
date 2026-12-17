#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-sandbox/test-util cannot be shipped in a release artifact"
);

/// Activation, exclusive entry and portable image capture.
pub mod wasm_sandbox;
