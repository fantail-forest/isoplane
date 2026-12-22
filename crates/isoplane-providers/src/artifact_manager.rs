//! Access to immutable application images. Type parameters let the sandbox
//! retain its private representation and a remote store retain its own lease.
//! A serving capability cannot construct preparation inputs or a capture.
use super::application_secret_source::{SettingsError, SettingsSnapshot};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, HostGrant, Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, SelectionVerifier, TemplateReference},
};
use std::{future::Future, sync::Arc, time::Duration};

mod release;
pub use release::{BaselineProfile, BaselinePublisher, Manifest, ReleaseAuthority, ReleasePin};

/// An artifact operation failed. Only a missing preparation record permits a new build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactError {
    /// The caller lacks authority for the operation or requested revision.
    #[error("artifact operation denied")]
    Denied,
    /// A referenced file, deployment or required input is absent.
    #[error("required deployment inputs are absent")]
    Missing,
    /// The referenced content could not be read or verified against its identity.
    #[error("artifact integrity or identity check failed")]
    Corrupt,
    /// A well-formed artifact requires another runtime, ABI or engine profile.
    #[error("incompatible runtime, ABI or engine profile")]
    Incompatible,
    /// The condition changed or another publication won. Load the current descriptor.
    #[error("another publication won or its inputs changed")]
    Conflict,
    /// A local storage operation failed before committing a reference.
    #[error("local storage operation failed")]
    Storage,
    /// A dependency was unavailable before any possible commit.
    #[error("artifact provider temporarily unavailable")]
    Unavailable,
    /// The reference may be visible. Reconcile it before attempting another write.
    #[error("publication may be visible, durability unconfirmed")]
    Unconfirmed,
}

/// Retry only a transient read of one pinned identity. The bound operation
/// must reauthorize that identity on every attempt. Never pass a capture,
/// initialization or write here. The caller supplies its runtime's timer.
pub async fn read_pinned<T, R, D>(
    mut read: impl FnMut() -> R,
    delay: impl Fn(Duration) -> D,
) -> Result<T, ArtifactError>
where
    R: Future<Output = Result<T, ArtifactError>>,
    D: Future<Output = ()>,
{
    for pause in [10, 30] {
        match read().await {
            Err(ArtifactError::Unavailable) => delay(Duration::from_millis(pause)).await,
            result => return result,
        }
    }
    read().await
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
    /// Verified identity of the prepared image and its bound settings.
    pub reference: TemplateReference,
    /// Deployment owner against which the host grant is checked.
    pub owner: String,
    /// Application limits and manifest captured for this revision.
    pub policy: AppManifest,
    /// Frozen host authority, valid only for this owner and reference.
    pub grant: HostGrant,
    /// Compilation tier carried into the registration and checked on activation.
    pub tier: CodeTier,
    /// Opaque provider backing retained until the last reader releases the lease.
    pub image: I,
}

impl<I> TemplateLease<I> {
    /// Check the requested revision, application, host grant and runtime before
    /// registration. The sandbox verifies the concrete image separately.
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
    /// Principal that authorized the input snapshot.
    pub owner: String,
    /// Manifest used for module admission and initialization limits.
    pub policy: AppManifest,
    /// Frozen configuration and the host grant for this preparation attempt.
    pub settings: SettingsSnapshot,
    /// Version and input identities required when publishing the result.
    pub condition: PublicationCondition,
    /// Application inputs and any pinned runtime needed by the initializer.
    pub bundle: B,
}

/// A snapshot has no executable write authority. The provider binds its
/// payload to the matching trusted baseline and publication condition.
pub struct Capture<P> {
    /// Revision that completed initialization.
    pub revision: Revision,
    /// Runtime used to initialize and restore the captured state.
    pub runtime: RuntimeVersion,
    /// Verified image output for this deployment.
    pub payload: P,
}

/// Lookup result for one revision. A failed read of a referenced image is an error.
pub enum Executable<I, B = std::convert::Infallible> {
    /// An image and its host policy are pinned for execution.
    Ready(Arc<TemplateLease<I>>),
    /// An authorized producer can initialize these frozen inputs.
    Inputs(Box<PreparationInputs<B>>),
    /// No reference exists and this read cannot request initialization inputs.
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

    /// Resolve an exact revision and runtime. Do not substitute a different revision or
    /// rebuild an invalid image.
    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<I, B>, ArtifactError>;

    /// Verify the capture and bind its reference to unchanged inputs. An installed
    /// reference must be durable. Development may return a session-scoped result.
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
    /// Restrict a serving reader to one requested template.
    pub fn bind(images: &'a dyn ArtifactManager<I>, reference: &'a TemplateReference) -> Self {
        Self { images, reference }
    }

    /// Identity against which the consumer must check a returned lease.
    pub fn reference(&self) -> &TemplateReference {
        self.reference
    }

    /// Read the selected revision and runtime without granting access to preparation
    /// inputs.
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
    /// Portable module and compatibility settings for this build.
    pub source: S,
    /// One allowance shared across all runtime initialization turns.
    pub limits: isoplane_contracts::capacity::InitializationLimits,
}

/// A verified reusable baseline with its storage retained by the image.
pub struct BaselineLease<I> {
    /// Runtime image that holds the underlying storage lease.
    pub image: I,
    /// Whether acquiring this baseline required native compilation.
    pub compiled: bool,
}

/// A verified reusable image and its publishable representation.
#[derive(Clone)]
pub struct BaselineImage<I, P> {
    /// Live verified mapping for subsequent application initialization.
    pub baseline: I,
    /// Encoded runtime-only image suitable for independent validation and publication.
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
