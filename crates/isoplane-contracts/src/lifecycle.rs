//! Common identities for prepared applications and their lifecycle.
use crate::identity::{
    RegistrationId, RegistrationTarget, Revision, RuntimeVersion, SettingsEpoch,
};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Digest of a protected settings envelope. This is a binding to the
/// published artifact. The settings epoch is independent of publication.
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
    Installation,
    Session,
}

/// Content identity only. The sandbox-verified manifest covers the ABI,
/// engine fingerprint, baseline, initialization inputs and payload digests.
/// This reference confers neither read access nor permission to publish.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TemplateReference {
    pub revision: Revision,
    pub runtime: RuntimeVersion,
    pub manifest_sha256: [u8; 32],
    pub settings: SettingsDigest,
    pub scope: TemplateScope,
}

/// Frozen immediately before preparation. The writer compares every field
/// when binding a capture, even if the initiating waiter has departed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublicationCondition {
    pub revision: Revision,
    pub runtime: RuntimeVersion,
    pub bundle: [u8; 32],
    pub baseline: Option<[u8; 32]>,
    pub initialization: [u8; 32],
    pub settings: SettingsEpoch,
    pub record_version: u64,
}

/// Opaque evidence issued only by the authority that loaded the selection.
/// Each authority has its own identity, even in a shared test process.
pub struct SelectionAuthority(Arc<()>);

impl SelectionAuthority {
    pub fn issue() -> Self {
        Self(Arc::new(()))
    }
    pub fn verifier(&self) -> SelectionVerifier {
        SelectionVerifier(self.0.clone())
    }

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

#[derive(Clone)]
pub struct SelectionVerifier(Arc<()>);

impl SelectionVerifier {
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

#[derive(Clone)]
pub struct SelectionProof {
    authority: Arc<()>,
    template: TemplateReference,
}

#[derive(Clone)]
pub enum RegistrationSource {
    Candidate,
    Selected(SelectionProof),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionDecision {
    Selected,
    /// The write is visible and must not be rolled back on a flush warning.
    VisibleUnconfirmed,
    Rejected,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainReport {
    pub pins: usize,
    pub work: usize,
    pub decision_pending: bool,
}
impl DrainReport {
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
    GuestOutputWithheld,
}

/// A missing timing means the phase was skipped or did not complete.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PreparationStages {
    pub preinit_ms: Option<f64>,
    pub prepared_encoding_ms: Option<f64>,
    pub publish_ms: Option<f64>,
}

/// Transient measurements for the client requesting preparation. They
/// confer no authority to activate or change a selection.
#[derive(Debug, Clone)]
pub struct PreparationReport {
    pub reused: bool,
    pub compiled: bool,
    pub capabilities: Vec<CapabilityCount>,
    pub warnings: Vec<PreparationWarning>,
    pub stages: PreparationStages,
    pub template: TemplateReference,
    pub elapsed: Duration,
    pub occupied: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparationPhase {
    Acquire,
    Preinit,
    PreparedEncoding,
    Publish,
}

/// Only the producer that supplied a preparation's inputs can receive its
/// diagnostic. Public reporting and error chains expose the phase and reason.
#[derive(Clone, thiserror::Error)]
#[error("preparation failed at {phase:?}: {cause}")]
pub struct PreparationFailure<Diagnostic = ()> {
    pub phase: PreparationPhase,
    pub stages: PreparationStages,
    #[source]
    pub cause: LifecycleError,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationFailure {
    Storage,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    #[error("operation outside the authorized deployment scope")]
    Denied,
    #[error("deployment or publication is no longer current")]
    Stale,
    #[error("unsupported runtime or executable profile")]
    Incompatible,
    #[error("application initialization failed")]
    Initialization,
    #[error("the prepared application failed verification")]
    Verification,
    #[error("application publication failed ({0:?})")]
    Publication(PublicationFailure),
    #[error("deployment service temporarily unavailable")]
    Unavailable,
    #[error("deployment still in use at the drain deadline ({0:?})")]
    TimedOut(DrainReport),
    #[error("execution stopped")]
    Stopped,
}

/// A generation-scoped hold on reuse during provisional publication.
/// Losing a hold resumes reuse only if no later hold or drain superseded it.
pub struct ReuseHold(Option<Box<dyn FnOnce(SelectionDecision) + Send + Sync>>);
impl ReuseHold {
    pub fn new(release: impl FnOnce(SelectionDecision) + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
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
    fn matches_policy(&self, policy: &crate::config::AppManifest) -> bool;
    fn hold_reuse(&self, successor: RegistrationId) -> Result<ReuseHold, LifecycleError>;
    fn retire(&self);
}

/// Only the original candidate receives this channel. A route pin can
/// keep a generation alive without keeping a decision open.
#[async_trait]
pub trait FirstUseDecision: Send + Sync {
    async fn first_use(&mut self) -> Result<(), LifecycleError>;
    fn confirm(&mut self, decision: SelectionDecision) -> Result<(), LifecycleError>;
    /// Return true when losing the owner rejected the candidate and its
    /// issuing endpoint must retire. An in-progress commit stays fenced.
    fn abandon(&mut self) -> bool;
}

pub enum RegistrationRole {
    Selected,
    Candidate(Box<dyn FirstUseDecision>),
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
    pub fn id(&self) -> RegistrationId {
        self.target.id()
    }
    pub fn matches_policy(&self, policy: &crate::config::AppManifest) -> bool {
        self.endpoint.matches_policy(policy)
    }
    pub fn template(&self) -> &TemplateReference {
        &self.template
    }
    pub fn target(&self) -> &RegistrationTarget {
        &self.target
    }
    pub fn can_decide(&self) -> bool {
        matches!(self.role, RegistrationRole::Candidate(_))
    }
    pub fn selected(&self) -> bool {
        matches!(self.role, RegistrationRole::Selected)
    }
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
    pub async fn first_use(&mut self) -> Result<(), LifecycleError> {
        self.decision()?.first_use().await
    }
    pub fn confirm(&mut self, decision: SelectionDecision) -> Result<(), LifecycleError> {
        self.decision()?.confirm(decision)
    }
    fn decision(&mut self) -> Result<&mut dyn FirstUseDecision, LifecycleError> {
        match &mut self.role {
            RegistrationRole::Candidate(owner) => Ok(owner.as_mut()),
            _ => Err(LifecycleError::Denied),
        }
    }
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
    async fn prepare(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<PreparationReport, PreparationFailure<Diagnostic>>;
    async fn register(
        &self,
        revision: &Revision,
        template: TemplateReference,
        source: RegistrationSource,
    ) -> Result<RevisionRegistration, LifecycleError>;
    async fn check_ready(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<(), LifecycleError>;
    async fn drain(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<DrainReport, LifecycleError>;
}
