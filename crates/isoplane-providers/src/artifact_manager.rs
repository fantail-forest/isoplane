//! Access to immutable application images. Type parameters let the sandbox
//! retain its private representation and a remote store retain its own lease.
//! A serving capability cannot construct preparation inputs or a capture.
use super::application_secret_source::{HostGrant, SettingsError, SettingsSnapshot};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, SelectionVerifier, TemplateReference},
};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactError {
    #[error("artifact operation denied")]
    Denied,
    #[error("required deployment inputs are absent")]
    Missing,
    #[error("artifact integrity or identity check failed")]
    Corrupt,
    #[error("incompatible runtime, ABI or engine profile")]
    Incompatible,
    #[error("another publication won or its inputs changed")]
    Conflict,
    #[error("local storage operation failed")]
    Storage,
    #[error("artifact provider temporarily unavailable")]
    Unavailable,
    #[error("publication may be visible, durability unconfirmed")]
    Unconfirmed,
}

impl From<SettingsError> for ArtifactError {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Denied => Self::Denied,
            SettingsError::Missing => Self::Missing,
            SettingsError::UnsafePermissions
            | SettingsError::Malformed
            | SettingsError::WrongEpoch => Self::Corrupt,
            SettingsError::Unavailable => Self::Unavailable,
        }
    }
}

/// The image retains its admitted backing and the exact host policy read
/// with it. Releasing the last holder allows the provider to collect it.
pub struct TemplateLease<I> {
    pub reference: TemplateReference,
    pub owner: String,
    pub policy: AppManifest,
    pub grant: HostGrant,
    pub tier: CodeTier,
    pub image: I,
}

impl<I> TemplateLease<I> {
    pub fn verify(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<(), ArtifactError> {
        if self.reference.revision != *revision || self.policy.name != revision.app {
            return Err(ArtifactError::Corrupt);
        }
        self.grant.check(&self.owner, revision)?;
        if &self.reference.runtime != runtime {
            return Err(ArtifactError::Incompatible);
        }
        Ok(())
    }
}

/// An admitted bundle includes its pinned baseline when required. Settings
/// are supplied only for this authorized attempt.
pub struct PreparationInputs<B> {
    pub owner: String,
    pub policy: AppManifest,
    pub settings: SettingsSnapshot,
    pub condition: PublicationCondition,
    pub bundle: B,
}

/// A snapshot has no executable write authority. The provider binds its
/// payload to the matching trusted baseline and publication condition.
pub struct Capture<P> {
    pub revision: Revision,
    pub runtime: RuntimeVersion,
    pub payload: P,
}

pub enum Executable<I, B = std::convert::Infallible> {
    Ready(Arc<TemplateLease<I>>),
    Inputs(Box<PreparationInputs<B>>),
    Unprepared,
}

/// Implementations authorize each method independently. The default reader
/// type has no way to request inputs or supply a private capture.
#[async_trait::async_trait]
pub trait ArtifactManager<I, B = std::convert::Infallible, P = std::convert::Infallible>:
    Send + Sync
where
    I: Send + Sync + 'static,
    B: Send + 'static,
    P: Send + 'static,
{
    /// Only the installed reader recognizes durable selection proofs.
    fn verifier(&self) -> Option<SelectionVerifier> {
        None
    }

    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<I, B>, ArtifactError>;

    async fn publish(
        &self,
        _capture: Capture<P>,
        _condition: PublicationCondition,
    ) -> Result<TemplateReference, ArtifactError> {
        Err(ArtifactError::Denied)
    }
}
