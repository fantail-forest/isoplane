//! Immutable provider values shared by registration and preparation.
use std::sync::Arc;

use isoplane_contracts::lifecycle::LifecycleError;
use isoplane_providers::artifact_manager::{
    read_pinned, ArtifactError, ArtifactManager, Executable,
};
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
pub(in crate::execution_engine) async fn read_executable<B, F>(
    lookup: impl FnMut() -> F,
) -> Result<Executable<Arc<ServingTemplate>, B>, LifecycleError>
where
    F: std::future::Future<Output = Result<Executable<Arc<ServingTemplate>, B>, ArtifactError>>,
{
    read_pinned(lookup, tokio::time::sleep)
        .await
        .map_err(read_error)
}

/// The serving capability cannot prepare on a cache miss.
pub(in crate::execution_engine) fn require_ready(
    image: Executable<Arc<ServingTemplate>>,
) -> Result<Arc<ServingImage>, LifecycleError> {
    match image {
        Executable::Ready(lease) => Ok(lease),
        Executable::Unprepared => Err(LifecycleError::Verification),
        Executable::Inputs(inputs) => match inputs.bundle {},
    }
}
