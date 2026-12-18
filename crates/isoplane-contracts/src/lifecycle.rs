//! Preparing a template and admitting a generation are separate operations.
//!
//! A producer prepares a revision under a frozen [`PublicationCondition`](crate::lifecycle::PublicationCondition).
//! A serving host registers the resulting [`TemplateReference`](crate::lifecycle::TemplateReference). For a new
//! candidate, retain the original [`RevisionRegistration`](crate::lifecycle::RevisionRegistration) for the publication
//! decision and give the provisional route a [pin](crate::lifecycle::RevisionRegistration::pin).
//! Wait for [first use](crate::lifecycle::RevisionRegistration::first_use) before writing the
//! selection, then [confirm](crate::lifecycle::RevisionRegistration::confirm) the write outcome.
//! On restart the host can reopen a selected revision with a [`SelectionProof`](crate::lifecycle::SelectionProof).
use crate::identity::{
    RegistrationId, RegistrationTarget, Revision, RuntimeVersion, SettingsEpoch,
};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Binds an installed receipt to the sealed settings, or a session image
/// to the frozen settings epoch. Omitted from diagnostic output.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SettingsDigest(pub [u8; 32]);

impl std::fmt::Debug for SettingsDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SettingsDigest(..)")
    }
}

/// Session-only backing can never be a restart selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TemplateScope {
    /// An installed publication that can be selected for restart.
    Installation,
    /// A temporary publication whose lifetime is limited to a development session.
    Session,
}

/// Content identity only. The sandbox-verified manifest covers the ABI,
/// engine fingerprint, baseline, initialization inputs and payload digests.
/// This reference confers neither read access nor permission to publish.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TemplateReference {
    /// The application and version that own the captured state.
    pub revision: Revision,
    /// The runtime needed to restore this image.
    pub runtime: RuntimeVersion,
    /// Digest of the verified manifest including its payload hashes.
    pub manifest_sha256: [u8; 32],
    /// Settings binding to verify on every acquisition.
    pub settings: SettingsDigest,
    /// Whether a durable selection may refer to this image.
    pub scope: TemplateScope,
}

/// Frozen immediately before preparation. The writer compares every field
/// when binding a capture, even if the initiating waiter has departed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublicationCondition {
    /// The immutable deployment under preparation.
    pub revision: Revision,
    /// Requested runtime, including its SDK version when shared.
    pub runtime: RuntimeVersion,
    /// Digest of the application inputs supplied for this revision.
    pub bundle: [u8; 32],
    /// Digest of the initialized shared runtime. A self-contained image has no baseline.
    pub baseline: Option<[u8; 32]>,
    /// Digest of the context that affects the result of initialization.
    pub initialization: [u8; 32],
    /// Identity of both guest configuration and host permissions before publication.
    pub settings: SettingsEpoch,
    /// Version of the provider record against which the write must commit.
    pub record_version: u64,
}

/// Opaque evidence issued only by the authority that loaded the selection.
/// Each authority has its own identity, even in a shared test process.
pub struct SelectionAuthority(Arc<()>);

impl SelectionAuthority {
    /// Start a new proof domain for an installation and its serving reader.
    pub fn issue() -> Self {
        Self(Arc::new(()))
    }
    /// Give the serving reader permission to check selections from this authority.
    pub fn verifier(&self) -> SelectionVerifier {
        SelectionVerifier(self.0.clone())
    }

    /// Attest to an installed reference after reading the durable selection. Session
    /// images cannot carry this proof.
    pub fn selected(&self, template: &TemplateReference) -> Result<SelectionProof, LifecycleError> {
        if template.scope != TemplateScope::Installation {
            return Err(LifecycleError::Denied);
        }
        Ok(SelectionProof {
            authority: self.0.clone(),
            template: template.clone(),
        })
    }
}

/// Checks a proof without granting the ability to issue one.
#[derive(Clone)]
pub struct SelectionVerifier(Arc<()>);

impl SelectionVerifier {
    /// Reject a different authority as denied and a different template as stale.
    pub fn check(
        &self,
        proof: &SelectionProof,
        template: &TemplateReference,
    ) -> Result<(), LifecycleError> {
        if !Arc::ptr_eq(&self.0, &proof.authority) {
            return Err(LifecycleError::Denied);
        }
        if &proof.template != template {
            return Err(LifecycleError::Stale);
        }
        Ok(())
    }
}

/// Evidence of selection for one exact template, valid only for the issuing authority.
#[derive(Clone)]
pub struct SelectionProof {
    authority: Arc<()>,
    template: TemplateReference,
}

/// How the first handler obtains permission to run.
#[derive(Clone)]
pub enum RegistrationSource {
    /// Require a first restore and a publication decision before guest entry.
    Candidate,
    /// Reopen a verified selection without requiring a new first-use decision.
    Selected(SelectionProof),
}

/// Result of the host selection write for a single candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionDecision {
    /// The host completed selection and can admit handlers.
    Selected,
    /// The write is visible and must not be rolled back on a flush warning.
    VisibleUnconfirmed,
    /// The candidate lost. Leave the previous selection in force.
    Rejected,
}

/// Outstanding users of a retired registration at the time of the check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Targets issued to callers that have yet to hand off or release their pin.
    pub pins: usize,
    /// Work still held on behalf of this generation.
    pub work: usize,
    /// A publisher has claimed first use and has yet to resolve the selection.
    pub decision_pending: bool,
}
impl DrainReport {
    /// Whether the generation can finish draining.
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

/// How many times initialization called one runtime capability.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CapabilityCount {
    /// The import's name.
    pub import: String,
    /// The number of calls the engine answered.
    pub calls: u32,
}

/// The producer may report the presence of output, never its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparationWarning {
    /// The initializer produced output that stays private to preparation.
    GuestOutputWithheld,
}

/// A missing timing means the phase was skipped or did not complete.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PreparationStages {
    /// Milliseconds spent initializing and checking the saved state.
    pub preinit_ms: Option<f64>,
    /// Milliseconds spent encoding the verified capture.
    pub prepared_encoding_ms: Option<f64>,
    /// Milliseconds spent publishing or reconciling a competing result.
    pub publish_ms: Option<f64>,
}

/// Transient measurements for the client requesting preparation. They
/// confer no authority to activate or change a selection.
#[derive(Debug, Clone)]
pub struct PreparationReport {
    /// An existing publication won. A competing writer can finish after this attempt has
    /// already run its own initializer.
    pub reused: bool,
    /// This attempt needed native compilation.
    pub compiled: bool,
    /// Guest import counts from this initialization. Empty on direct reuse.
    pub capabilities: Vec<CapabilityCount>,
    /// Nonfatal preparation events suitable for the client.
    pub warnings: Vec<PreparationWarning>,
    /// Wall times for completed phases of this attempt.
    pub stages: PreparationStages,
    /// The reference a serving host can register.
    pub template: TemplateReference,
    /// Wall time reported by the shared preparation or reuse lookup.
    pub elapsed: Duration,
    /// Measured initialization work, excluding idle waits. Absent on direct reuse.
    pub occupied: Option<Duration>,
}

/// The stage at which preparation stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparationPhase {
    /// Resolve the existing publication or bind the inputs to an attempt.
    Acquire,
    /// Admit, initialize and verify the application.
    Preinit,
    /// Encode the verified capture for the artifact provider.
    PreparedEncoding,
    /// Transfer the capture and obtain the winning reference.
    Publish,
}

/// Only the producer that supplied a preparation's inputs can receive its
/// diagnostic. Public reporting and error chains expose the phase and reason.
#[derive(Clone, thiserror::Error)]
#[error("preparation failed at {phase:?}: {cause}")]
pub struct PreparationFailure<Diagnostic = ()> {
    /// Where the attempt failed.
    pub phase: PreparationPhase,
    /// Measurements available up to the failure.
    pub stages: PreparationStages,
    /// Lifecycle classification for recovery and public reporting.
    #[source]
    pub cause: LifecycleError,
    /// Additional evidence reserved for the authorized producer.
    pub diagnostic: Diagnostic,
}

impl<D> std::fmt::Debug for PreparationFailure<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparationFailure")
            .field("phase", &self.phase)
            .field("stages", &self.stages)
            .field("cause", &self.cause)
            .finish_non_exhaustive()
    }
}

impl<D> PreparationFailure<D> {
    /// Discard private evidence before forwarding the failure to a client.
    pub fn into_report(self) -> PreparationFailure {
        PreparationFailure {
            phase: self.phase,
            stages: self.stages,
            cause: self.cause,
            diagnostic: (),
        }
    }
}

impl<D: Default> From<LifecycleError> for PreparationFailure<D> {
    fn from(cause: LifecycleError) -> Self {
        Self {
            phase: PreparationPhase::Acquire,
            stages: PreparationStages::default(),
            cause,
            diagnostic: D::default(),
        }
    }
}

/// Whether a failed write might already be visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationFailure {
    /// Storage failed before committing a reference.
    Storage,
    /// The reference may be visible. Read it back and reconcile before any further write.
    Unconfirmed,
}

/// Failure of a lifecycle operation, independent of the backing provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    /// The caller lacks authority for this operation, scope or decision.
    #[error("operation outside the authorized deployment scope")]
    Denied,
    /// The generation, condition or decision changed. Read the current state.
    #[error("deployment or publication is no longer current")]
    Stale,
    /// The requested runtime or profile cannot serve this revision.
    #[error("unsupported runtime or executable profile")]
    Incompatible,
    /// The guest failed to initialize. A new attempt may repeat side effects and needs
    /// fresh authorization.
    #[error("application initialization failed")]
    Initialization,
    /// A required artifact is missing, mismatched or cannot be restored.
    #[error("the prepared application failed verification")]
    Verification,
    /// Follow the commit certainty of the enclosed write failure.
    #[error("application publication failed ({0:?})")]
    Publication(PublicationFailure),
    /// A transient dependency or capacity failure prevented the operation from completing.
    #[error("deployment service temporarily unavailable")]
    Unavailable,
    /// Drain reached its deadline with outstanding owners. The generation remains retired.
    #[error("deployment still in use at the drain deadline ({0:?})")]
    TimedOut(DrainReport),
    /// The service or preparation attempt stopped.
    #[error("execution stopped")]
    Stopped,
}

/// A generation-scoped hold on reuse during provisional publication.
/// Losing a hold resumes reuse only if no later hold or drain superseded it.
pub struct ReuseHold(Option<Box<dyn FnOnce(SelectionDecision) + Send + Sync>>);
impl ReuseHold {
    /// Bind the decision to the named successor. Dropping the hold reports rejection.
    pub fn new(release: impl FnOnce(SelectionDecision) + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
    /// Consume the hold and report selection or rollback once.
    pub fn resolve(mut self, decision: SelectionDecision) {
        if let Some(release) = self.0.take() {
            release(decision);
        }
    }
}
impl Drop for ReuseHold {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release(SelectionDecision::Rejected);
        }
    }
}

/// The implementation binds these operations to one generation. Neither
/// the publisher nor the ingress layer sees engine state or storage hooks.
pub trait RegistrationEndpoint: Send + Sync {
    /// Check the application policy bound to this generation.
    fn matches_policy(&self, policy: &crate::config::AppManifest) -> bool;
    /// Suspend reuse while this successor is provisional.
    fn hold_reuse(&self, successor: RegistrationId) -> Result<ReuseHold, LifecycleError>;
    /// Withdraw the generation from future lookups.
    fn retire(&self);
}

/// Only the original candidate receives this channel. A route pin can
/// keep a generation alive without keeping a decision open.
#[async_trait]
pub trait FirstUseDecision: Send + Sync {
    /// Wait for a successful restore and claim the decision under the same fence as drain.
    async fn first_use(&mut self) -> Result<(), LifecycleError>;
    /// Resolve the claim. Repeating the same decision succeeds and a contradiction is
    /// stale.
    fn confirm(&mut self, decision: SelectionDecision) -> Result<(), LifecycleError>;
    /// Return true when losing the owner rejected the candidate and its
    /// issuing endpoint must retire. An in-progress commit stays fenced.
    fn abandon(&mut self) -> bool;
}

/// Rights that accompany a registration pin.
pub enum RegistrationRole {
    /// This registration requires no publication decision.
    Selected,
    /// The unique owner of the first-use decision.
    Candidate(Box<dyn FirstUseDecision>),
    /// A pin that cannot decide the fate of a pending candidate.
    Observer,
}

/// Opaque pin. A second registration may observe the same address but
/// never inherits authority to decide or reject the candidate.
pub struct RevisionRegistration {
    template: TemplateReference,
    target: RegistrationTarget,
    endpoint: Arc<dyn RegistrationEndpoint>,
    role: RegistrationRole,
}
impl RevisionRegistration {
    /// Bind a target and its verified template to the endpoint for one engine generation.
    pub fn new(
        target: RegistrationTarget,
        template: TemplateReference,
        endpoint: Arc<dyn RegistrationEndpoint>,
        role: RegistrationRole,
    ) -> Self {
        Self {
            target,
            template,
            endpoint,
            role,
        }
    }
    /// Identity for readiness checks and drain, distinct across re-registrations.
    pub fn id(&self) -> RegistrationId {
        self.target.id()
    }
    /// Compare the entire manifest with the one held by the registered generation.
    pub fn matches_policy(&self, policy: &crate::config::AppManifest) -> bool {
        self.endpoint.matches_policy(policy)
    }
    /// Verified reference retained by the registration.
    pub fn template(&self) -> &TemplateReference {
        &self.template
    }
    /// Source of per-request pins. Retirement stops new acquisitions.
    pub fn target(&self) -> &RegistrationTarget {
        &self.target
    }
    /// Whether this handle owns the candidate decision channel.
    pub fn can_decide(&self) -> bool {
        matches!(self.role, RegistrationRole::Candidate(_))
    }
    /// Whether this handle was issued without a pending decision. This describes its role,
    /// even after a candidate is confirmed.
    pub fn selected(&self) -> bool {
        matches!(self.role, RegistrationRole::Selected)
    }
    /// Keep the same generation alive without duplicating a decision channel.
    pub fn pin(&self) -> Self {
        Self::new(
            self.target.clone(),
            self.template.clone(),
            self.endpoint.clone(),
            if self.selected() {
                RegistrationRole::Selected
            } else {
                RegistrationRole::Observer
            },
        )
    }
    /// Wait for the first restore and claim publication. A successful claim keeps drain
    /// waiting for the decision.
    pub async fn first_use(&mut self) -> Result<(), LifecycleError> {
        self.decision()?.first_use().await
    }
    /// Resolve the claimed decision. Use [SelectionDecision::VisibleUnconfirmed] when the
    /// write is visible despite a durability warning.
    pub fn confirm(&mut self, decision: SelectionDecision) -> Result<(), LifecycleError> {
        self.decision()?.confirm(decision)
    }
    fn decision(&mut self) -> Result<&mut dyn FirstUseDecision, LifecycleError> {
        match &mut self.role {
            RegistrationRole::Candidate(owner) => Ok(owner.as_mut()),
            _ => Err(LifecycleError::Denied),
        }
    }
    /// Pause pooling for a staged replacement. Only the current successor can restore
    /// reuse or retire this generation.
    pub fn hold_reuse(&self, successor: RegistrationId) -> Result<ReuseHold, LifecycleError> {
        self.endpoint.hold_reuse(successor)
    }
    /// Permanently close issuance without waiting for accepted owners.
    pub fn retire(&self) {
        self.endpoint.retire()
    }
}
impl Drop for RevisionRegistration {
    fn drop(&mut self) {
        if let RegistrationRole::Candidate(owner) = &mut self.role {
            if owner.abandon() {
                self.endpoint.retire();
            }
        }
    }
}

/// The provider-bound host interface. Preparing or registering alone cannot
/// switch traffic. A drain always addresses the exact registration generation.
#[async_trait]
pub trait ApplicationLifecycle<Diagnostic = ()>: Send + Sync {
    /// Return a verified publication. Producers can initialize missing images and join
    /// work for identical inputs. A serving reader can only verify an existing image.
    async fn prepare(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<PreparationReport, PreparationFailure<Diagnostic>>;
    /// Pin a template under the supplied source. An identical repeat returns a new pin
    /// without reopening first use.
    async fn register(
        &self,
        revision: &Revision,
        template: TemplateReference,
        source: RegistrationSource,
    ) -> Result<RevisionRegistration, LifecycleError>;
    /// Try a disposable restore for this generation by the deadline. Success does not
    /// confirm first use or select traffic.
    async fn check_ready(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<(), LifecycleError>;
    /// Stop issuing pins and wait for pending selection, issued targets and work. A
    /// timeout reports the remaining owners. Repeating a completed drain is harmless.
    async fn drain(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<DrainReport, LifecycleError>;
}
