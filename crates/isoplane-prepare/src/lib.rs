// On Linux, preparation loads a published runtime baseline's native code.
#![cfg_attr(not(target_os = "linux"), forbid(unsafe_code))]

#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-prepare/test-util cannot be shipped in a release artifact"
);

mod initialize;
mod network;
pub mod package;
pub use network::{InitializationDestinations, InitializationNetwork};

pub use initialize::{Initialization, Initialized};

pub use isoplane_sandbox::wasm_sandbox::api::CaptureError as PrepareError;
mod request;
pub use request::BuildRequest;

mod product;
pub use product::BuildProduct;

#[cfg(target_os = "linux")]
mod provider;
#[cfg(target_os = "linux")]
pub use provider::{LocalPreparation, Preparation};

/// The module preparation compiles for `wasm`: `wasm` itself, or, when it has an initializer,
/// `wasm` rewritten so that what initialization leaves can be captured. A compile of this module
/// in a node's compilation cache is what that node's preparations reuse.
#[cfg(any(test, feature = "test-util"))]
pub fn compiled_module(wasm: &[u8]) -> anyhow::Result<Vec<u8>> {
    isoplane_sandbox::wasm_sandbox::admission::ModuleAdmission::expose_state(wasm)
}

mod baseline;
#[cfg(target_os = "linux")]
pub use baseline::PublishedBaseline;
pub use baseline::{BaselineRequest, PreparedApplication, PreparedBaseline, RuntimeBaseline};

pub mod preinit;
