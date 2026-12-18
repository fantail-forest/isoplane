//! Immutable provider values shared by registration and preparation.
use std::sync::Arc;

use isoplane_contracts::lifecycle::LifecycleError;
use isoplane_providers::artifact_manager::{ArtifactError, ArtifactManager};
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
