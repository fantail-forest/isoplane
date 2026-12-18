//! Immutable provider values shared by registration and preparation.
use std::sync::Arc;

use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::LifecycleError,
};
use isoplane_providers::artifact_manager::{ArtifactError, ArtifactManager, Executable};
use isoplane_sandbox::wasm_sandbox::ServingTemplate;

/// Verified executable backing, authorization and immutable policy.
pub type ServingImage = isoplane_sandbox::wasm_sandbox::ExecutableLease;
/// A read-only provider cannot supply private inputs or accept captures.
pub type ServingArtifacts = dyn ArtifactManager<Arc<ServingTemplate>>;

pub(in crate::execution_engine) fn read_error(error: ArtifactError) -> LifecycleError {
    match error {
        ArtifactError::Denied => LifecycleError::Denied,
        ArtifactError::Conflict => LifecycleError::Stale,
        ArtifactError::Incompatible => LifecycleError::Incompatible,
        ArtifactError::Missing | ArtifactError::Corrupt => LifecycleError::Verification,
        ArtifactError::Unavailable | ArtifactError::Storage => LifecycleError::Unavailable,
        ArtifactError::Unconfirmed => LifecycleError::Publication(
            isoplane_contracts::lifecycle::PublicationFailure::Unconfirmed,
        ),
    }
}

/// Only an unavailable read is transient. Retry that exact identity after
/// releasing the failed request. Capture, initialization and publication
/// are outside the retry loop, even when reconciling a competing write.
pub(in crate::execution_engine) async fn read_executable<B: Send + 'static, P: Send + 'static>(
    images: &dyn ArtifactManager<Arc<ServingTemplate>, B, P>,
    revision: &Revision,
    runtime: &RuntimeVersion,
) -> Result<Executable<Arc<ServingTemplate>, B>, LifecycleError> {
    let mut backoff = [10, 30].into_iter();
    loop {
        match images.executable(revision, runtime).await {
            Err(ArtifactError::Unavailable) => {
                let Some(delay) = backoff.next() else {
                    return Err(LifecycleError::Unavailable);
                };
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            result => return result.map_err(read_error),
        }
    }
}

/// The serving capability cannot prepare on a cache miss.
pub(in crate::execution_engine) async fn read_serving(
    images: &ServingArtifacts,
    revision: &Revision,
    runtime: &RuntimeVersion,
) -> Result<Arc<ServingImage>, LifecycleError> {
    match read_executable(images, revision, runtime).await? {
        Executable::Ready(lease) => Ok(lease),
        Executable::Unprepared => Err(LifecycleError::Verification),
        Executable::Inputs(inputs) => match inputs.bundle {},
    }
}
