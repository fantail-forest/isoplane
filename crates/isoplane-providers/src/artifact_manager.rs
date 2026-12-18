//! Access to immutable application images. Type parameters let the sandbox
//! retain its private representation and a remote store retain its own lease.
//! A serving capability cannot construct preparation inputs or a capture.
use super::application_secret_source::{SettingsError, SettingsSnapshot};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, HostGrant, Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, SelectionVerifier, TemplateReference},
};
use std::sync::Arc;

mod release;
pub use release::{BaselineProfile, BaselinePublisher, Manifest, ReleaseAuthority};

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

impl From<crate::application_metadata_source::RecordError> for ArtifactError {
    fn from(value: crate::application_metadata_source::RecordError) -> Self {
        use crate::application_metadata_source::RecordError;
        match value {
            RecordError::Denied => Self::Denied,
            RecordError::Missing => Self::Missing,
            RecordError::Stale => Self::Conflict,
            RecordError::Corrupt => Self::Corrupt,
            RecordError::Unavailable => Self::Unavailable,
            RecordError::Unconfirmed => Self::Unconfirmed,
        }
    }
}

impl From<SettingsError> for ArtifactError {
    fn from(error: SettingsError) -> Self {
        crate::application_metadata_source::RecordError::from(error).into()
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
        // No concurrent write can explain a mismatched grant inside a
        // completed lease. Fail verification of the returned artifact.
        self.grant
            .verify(&self.owner, &self.reference)
            .map_err(|error| match error {
                SettingsError::WrongEpoch => ArtifactError::Corrupt,
                other => other.into(),
            })?;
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

/// A read for one selected template. The holder can retry this exact
/// lookup without selecting another revision, requesting preparation
/// inputs or publishing a replacement.
pub struct ExecutableRead<'a, I> {
    images: &'a dyn ArtifactManager<I>,
    reference: &'a TemplateReference,
}

impl<'a, I: Send + Sync + 'static> ExecutableRead<'a, I> {
    pub fn bind(images: &'a dyn ArtifactManager<I>, reference: &'a TemplateReference) -> Self {
        Self { images, reference }
    }

    pub fn reference(&self) -> &TemplateReference {
        self.reference
    }

    pub async fn executable(&self) -> Result<Executable<I>, ArtifactError> {
        self.images
            .executable(&self.reference.revision, &self.reference.runtime)
            .await
    }
}

/// A portable runtime and target chosen by the trusted builder. A private
/// application bundle and deployment settings are never part of this request.
#[derive(Clone)]
pub struct BaselineRequest<S> {
    pub source: S,
    pub limits: isoplane_contracts::capacity::InitializationLimits,
}

/// A verified reusable baseline with its storage retained by the image.
pub struct BaselineLease<I> {
    pub image: I,
    pub compiled: bool,
}

/// A verified reusable image and its publishable representation.
#[derive(Clone)]
pub struct BaselineImage<I, P> {
    pub baseline: I,
    pub product: P,
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::lifecycle::{SettingsDigest, TemplateScope};

    #[test]
    fn settings_failures_retain_the_recovery_action_through_metadata() {
        use crate::application_metadata_source::RecordError;
        for (source, record, artifact) in [
            (
                SettingsError::Missing,
                RecordError::Missing,
                ArtifactError::Missing,
            ),
            (
                SettingsError::Denied,
                RecordError::Denied,
                ArtifactError::Denied,
            ),
            (
                SettingsError::UnsafePermissions,
                RecordError::Denied,
                ArtifactError::Denied,
            ),
            (
                SettingsError::Malformed,
                RecordError::Corrupt,
                ArtifactError::Corrupt,
            ),
            (
                SettingsError::WrongEpoch,
                RecordError::Stale,
                ArtifactError::Conflict,
            ),
            (
                SettingsError::Unavailable,
                RecordError::Unavailable,
                ArtifactError::Unavailable,
            ),
        ] {
            assert_eq!(RecordError::from(source), record);
            assert_eq!(ArtifactError::from(record), artifact);
            assert_eq!(ArtifactError::from(source), artifact);
        }
    }

    #[test]
    fn registration_rejects_a_grant_from_another_capture_of_the_same_revision() {
        let revision = Revision::new("app", "one");
        let runtime = RuntimeVersion::SharedRuntime {
            sdk_version: "1.0".into(),
        };
        let settings =
            SettingsSnapshot::freeze("owner", revision.clone(), Default::default(), vec![])
                .unwrap();
        let reference = TemplateReference {
            revision: revision.clone(),
            runtime: runtime.clone(),
            manifest_sha256: [1; 32],
            settings: SettingsDigest([2; 32]),
            scope: TemplateScope::Installation,
        };
        let grant = settings.authorize_installed("owner", &reference).unwrap();
        let mut lease = TemplateLease {
            grant,
            reference,
            owner: "owner".into(),
            policy: serde_json::from_value(serde_json::json!({"name":"app"})).unwrap(),
            image: (),
            tier: CodeTier::Fast,
        };
        let check = |lease: &TemplateLease<()>| lease.verify(&revision, &runtime);
        check(&lease).unwrap();
        lease.reference.settings.0[0] ^= 1;
        assert_eq!(check(&lease), Err(ArtifactError::Corrupt));
        lease.reference.settings.0[0] ^= 1;
        lease.reference.manifest_sha256[0] ^= 1;
        assert_eq!(check(&lease), Err(ArtifactError::Corrupt));
        lease.grant = settings.authorize("owner", &revision).unwrap();
        lease.reference.settings = settings.epoch().session_digest();
        assert_eq!(check(&lease), Err(ArtifactError::Corrupt));
        lease.reference.scope = TemplateScope::Session;
        check(&lease).unwrap();
        lease.reference.settings.0[0] ^= 1;
        assert_eq!(check(&lease), Err(ArtifactError::Corrupt));
    }
}
