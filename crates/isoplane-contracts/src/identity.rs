use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// The same application competes for the same admission capacity while
/// its old and new deployments overlap. A lookup binds this key before placement.
/// Sources can compare it without interpreting the publisher's namespace.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ApplicationId {
    owner: Arc<str>,
    name: Arc<str>,
}

impl ApplicationId {
    fn new(owner: String, revision: &Revision) -> Self {
        Self {
            owner: owner.into(),
            name: revision.app.as_str().into(),
        }
    }
}

impl OpaqueId for ApplicationId {}

/// A deployment name is scoped to the publishing application. It is
/// independent of the runtime version and the registration generation.
/// Receipts and command messages use the original string encoding.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct DeploymentId(String);

impl OpaqueId for DeploymentId {}

impl DeploymentId {
    /// Blank deployment names cannot bind a receipt or bundle.
    pub fn is_blank(&self) -> bool {
        self.0.trim().is_empty()
    }

    /// The unqualified deployment name carried by operator commands and receipts.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeploymentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<String> for DeploymentId {
    fn from(version: String) -> Self {
        Self(version)
    }
}

impl From<&str> for DeploymentId {
    fn from(version: &str) -> Self {
        Self(version.to_owned())
    }
}

/// One immutable deployment of an application, including its captured settings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Revision {
    /// Application name within its owner’s namespace.
    pub app: String,
    /// Identifies the deployed code and settings together.
    pub version: DeploymentId,
}

impl Revision {
    /// A revision must identify both an application and a deployment.
    /// Checking presence leaves the exact spelling used for equality intact.
    pub fn is_complete(&self) -> bool {
        !self.app.trim().is_empty() && !self.version.is_blank()
    }

    /// Combine an application name and deployment ID without issuing a registration.
    pub fn new(app: impl Into<String>, version: impl Into<DeploymentId>) -> Self {
        Self {
            app: app.into(),
            version: version.into(),
        }
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.app, self.version)
    }
}

/// Digest of the complete authenticated runtime release, including the
/// authorized name, signer, build profile and prepared output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct BaselineId([u8; 32]);

impl OpaqueId for BaselineId {}

impl BaselineId {
    /// Identify a complete release by the digest of its authenticated binding.
    pub fn from_release_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }
}

impl fmt::Display for BaselineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// A guest-visible operation label. A label alone confers no right to
/// settle an operation. The callback checks its scope and generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct OperationId(u64);

impl OperationId {
    /// The guest record has no cancellation operation, or this background
    /// turn was requested without a completed operation.
    pub const NONE: Self = Self(crate::guest::invocation::INVALID_FUTURE);

    pub const fn number(self) -> u64 {
        self.0
    }
}

impl From<u64> for OperationId {
    fn from(number: u64) -> Self {
        Self(number)
    }
}

/// An instance's guest-visible dispatch label. This can select existing work
/// within a store, but confers no authority outside it. Host correlation uses
/// InvocationId even when multiple turns share the background label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct DispatchId(u64);

impl DispatchId {
    /// No dispatch is active during initialization and between turns.
    pub const NONE: Self = Self(0);
    /// Guest work charged to the resident instance.
    pub const BACKGROUND: Self = Self(crate::guest::invocation::INSTANCE_WORK);

    /// Bind a label at admission or when reading a guest argument.
    pub const fn from_number(number: u64) -> Self {
        Self(number)
    }

    /// Preserve the guest protocol and numeric telemetry fields.
    pub const fn number(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DispatchId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Process-local identity allocated for an application instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
pub struct InstanceId(u64);

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "i{}", self.0)
    }
}

fn issue(counter: &AtomicU64) -> Option<u64> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .ok()
}

impl InstanceId {
    /// Numeric correlation for telemetry and the instance index.
    pub const fn sequence(self) -> u64 {
        self.0
    }

    /// Supply a repeatable identity to an isolated test installation.
    #[cfg(feature = "test-util")]
    pub const fn fixture(sequence: u64) -> Self {
        Self(sequence)
    }

    /// Reserve zero and the terminal counter value. Never reuse an identity.
    pub fn issue() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        issue(&NEXT).map(Self)
    }
}

/// A registration generation cannot be reused after retirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegistrationId(u64);

impl OpaqueId for RegistrationId {}

/// Trusted attribution shared by the route, admission and accounting.
/// An observer can keep it without retaining a lookup or any executable data.
pub struct RegistrationIdentity {
    application: ApplicationId,
    revision: Revision,
    id: RegistrationId,
}

impl RegistrationIdentity {
    /// The generation that admitted this deployment, even after replacement.
    pub fn id(&self) -> RegistrationId {
        self.id
    }

    /// The immutable deployment bound to this generation.
    pub fn revision(&self) -> &Revision {
        &self.revision
    }
}

impl fmt::Debug for RegistrationIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrationIdentity")
            .field("id", &self.id)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

/// Only the owner of an installed generation can publish a destination
/// for it. Knowing the numeric correlation ID grants no dispatch rights.
pub struct RegistrationAuthority(Arc<RegistrationIdentity>);

impl RegistrationAuthority {
    /// Bind a fresh generation to this owner and revision. Exhaustion
    /// refuses registration before any target is published.
    pub fn issue(tenant: String, revision: Revision) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = RegistrationId(issue(&NEXT)?);
        Some(Self(Arc::new(RegistrationIdentity {
            application: ApplicationId::new(tenant, &revision),
            revision,
            id,
        })))
    }

    /// Identifies this generation through its final drain.
    pub fn id(&self) -> RegistrationId {
        self.0.id
    }

    /// Attribute work before exposing the registration to route lookup.
    pub fn identity(&self) -> &Arc<RegistrationIdentity> {
        &self.0
    }

    /// Namespace to charge for work performed under this authority.
    pub fn tenant(&self) -> &str {
        &self.0.application.owner
    }

    /// Each lookup checks the generation fence and obtains a new hold. A
    /// publisher can retain this address without preventing retirement.
    pub fn publish(
        &self,
        tier: CodeTier,
        acquire: impl Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync + 'static,
    ) -> RegistrationTarget {
        RegistrationTarget {
            address: self.0.clone(),
            tier,
            acquire: Arc::new(acquire),
        }
    }
}

/// A trusted local publisher can verify the owner before exposing routes.
/// The source receives only the resulting one-shot invocation target.
#[derive(Clone)]
pub struct RegistrationTarget {
    address: Arc<RegistrationIdentity>,
    tier: CodeTier,
    acquire: Arc<dyn Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync>,
}

impl fmt::Debug for RegistrationTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrationTarget")
            .field("revision", self.revision())
            .field("tier", &self.tier)
            .field("registration", &self.id())
            .finish_non_exhaustive()
    }
}

impl RegistrationTarget {
    /// The generation that will issue each successful lookup.
    pub fn id(&self) -> RegistrationId {
        self.address.id
    }

    /// Owner to check before publishing the configured routes.
    pub fn tenant(&self) -> &str {
        &self.address.application.owner
    }

    /// Deployment selected by every pin on this target.
    pub fn revision(&self) -> &Revision {
        &self.address.revision
    }

    /// Issue one right while the generation accepts lookups.
    pub fn pin(&self, backing: Arc<dyn Send + Sync>) -> Option<InvocationTarget> {
        self.issue(backing, None)
    }

    /// Require the named resident. If it leaves, this attempt must end
    /// without restoring a replacement or entering another instance.
    pub fn pin_instance(
        &self,
        instance: InstanceId,
        backing: Arc<dyn Send + Sync>,
    ) -> Option<InvocationTarget> {
        self.issue(backing, Some(instance))
    }

    fn issue(
        &self,
        backing: Arc<dyn Send + Sync>,
        instance: Option<InstanceId>,
    ) -> Option<InvocationTarget> {
        Some(InvocationTarget {
            identity: self.local(instance),
            backing: Arc::new(LookupBacking {
                _route: backing,
                registration: OnceLock::from((self.acquire)()?),
            }),
        })
    }

    fn local(&self, instance: Option<InstanceId>) -> TargetIdentity {
        TargetIdentity(Selection::Local {
            registration: self.address.clone(),
            tier: self.tier,
            instance,
        })
    }
}

/// The pool and placement epoch authenticated by a host adapter. The engine
/// neither interprets a pool name nor chooses a placement epoch.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PlacementScope {
    pool: Arc<str>,
    generation: u64,
}

impl PlacementScope {
    /// Establish the scope from a trusted placement record.
    pub fn new(pool: impl Into<Arc<str>>, generation: u64) -> Self {
        Self {
            pool: pool.into(),
            generation,
        }
    }
}

/// Authorized lookup before a runner is known. No transport credentials or
/// local registration are carried by the placement identity.
#[derive(PartialEq, Eq)]
pub struct RoutePin {
    application: ApplicationId,
    revision: Revision,
    scope: PlacementScope,
    instance: Option<InstanceId>,
}

impl fmt::Debug for RoutePin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutePin")
            .field("revision", &self.revision)
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

impl RoutePin {
    /// Bind the exact constraints of one authorized route or verified grant.
    pub fn new(
        owner: String,
        revision: Revision,
        scope: PlacementScope,
        instance: Option<InstanceId>,
    ) -> Self {
        Self {
            application: ApplicationId::new(owner, &revision),
            revision,
            scope,
            instance,
        }
    }

    /// Key into the adapter's pool assignments without interpreting their encoding.
    pub fn scope(&self) -> &PlacementScope {
        &self.scope
    }

    /// Before granting work, distinguish a route outside the authorized
    /// scope from a superseded assignment within it.
    pub fn authorize(&self, current: &Self) -> Result<(), crate::dispatch::Refusal> {
        use crate::dispatch::Refusal;
        if self.application.owner != current.application.owner
            || self.scope.pool != current.scope.pool
        {
            return Err(Refusal::Forbidden);
        }
        if self != current {
            return Err(Refusal::StaleTarget);
        }
        Ok(())
    }

    /// Issue one attempt. A retained observation cannot issue another.
    pub fn issue(self, backing: Arc<dyn Send + Sync>) -> InvocationTarget {
        InvocationTarget {
            identity: TargetIdentity(Selection::Placement(Arc::new(self))),
            backing: Arc::new(LookupBacking {
                _route: backing,
                registration: OnceLock::new(),
            }),
        }
    }
}

/// Attribution without the right to dispatch or a hold on the backing.
#[derive(Debug, Clone)]
pub struct TargetIdentity(Selection);

// Clones can observe a selection past the end of the request. Keep the
// owning pointers private so a remaining observer can only borrow a pin.
#[derive(Debug, Clone)]
enum Selection {
    Local {
        registration: Arc<RegistrationIdentity>,
        tier: CodeTier,
        instance: Option<InstanceId>,
    },
    Placement(Arc<RoutePin>),
}

impl TargetIdentity {
    /// The selected generation and code tier, once a runner has been bound.
    pub fn local_registration(&self) -> Option<(RegistrationId, CodeTier)> {
        match &self.0 {
            Selection::Local {
                registration, tier, ..
            } => Some((registration.id(), *tier)),
            Selection::Placement(_) => None,
        }
    }

    /// Compare the original placement with the host's grant before binding.
    pub fn placement(&self) -> Option<&RoutePin> {
        match &self.0 {
            Selection::Placement(pin) => Some(pin),
            Selection::Local { .. } => None,
        }
    }

    /// The admission key shared across overlapping deployments.
    pub fn application(&self) -> &ApplicationId {
        match &self.0 {
            Selection::Local { registration, .. } => &registration.application,
            Selection::Placement(pin) => &pin.application,
        }
    }

    /// Deployment resolved before the caller waits for admission.
    pub fn revision(&self) -> &Revision {
        match &self.0 {
            Selection::Local { registration, .. } => registration.revision(),
            Selection::Placement(pin) => &pin.revision,
        }
    }

    /// An instance constraint rules out redirecting to any other resident.
    pub fn instance(&self) -> Option<InstanceId> {
        match &self.0 {
            Selection::Local { instance, .. } => *instance,
            Selection::Placement(pin) => pin.instance,
        }
    }
}

// A grant can arrive after delivery has taken its lease. Both paths must
// retain the same lookup through the later of execution and delivery.
struct LookupBacking {
    _route: Arc<dyn Send + Sync>,
    registration: OnceLock<Arc<dyn Send + Sync>>,
}

/// A read-only hold on the selected route through body end.
#[must_use = "dropping this lease releases the delivery hold on the route"]
pub struct DeliveryLease {
    _backing: Arc<LookupBacking>,
}

/// A single dispatch right. Its delivery lease alone cannot start work.
pub struct InvocationTarget {
    identity: TargetIdentity,
    backing: Arc<LookupBacking>,
}

impl InvocationTarget {
    pub(crate) fn binding(&self) -> DispatchBinding {
        DispatchBinding(Arc::downgrade(&self.backing))
    }

    /// Retain backing independently of the execution permit.
    pub fn retain(&self) -> DeliveryLease {
        DeliveryLease {
            _backing: self.backing.clone(),
        }
    }

    /// Correlate the lookup without extending its backing lease.
    pub fn identity(&self) -> &TargetIdentity {
        &self.identity
    }

    /// Bind once after the adapter has authenticated the grant, attempt and
    /// runner session. A failed binding consumes this attempt. After a grant
    /// the adapter settles that failure through the existing receipt.
    pub fn bind(
        mut self,
        grant: &RoutePin,
        runner: &RegistrationTarget,
    ) -> Result<Self, crate::outcome::TerminalReason> {
        use crate::outcome::TerminalReason::EntryRefused;
        let pin = self.identity.placement().ok_or(EntryRefused)?;
        pin.authorize(grant).map_err(|_| EntryRefused)?;
        if pin.application.owner.as_ref() != runner.tenant() || pin.revision != *runner.revision() {
            return Err(EntryRefused);
        }
        let hold = (runner.acquire)().ok_or(EntryRefused)?;
        self.backing
            .registration
            .set(hold)
            .map_err(|_| EntryRefused)?;
        self.identity = runner.local(pin.instance);
        Ok(self)
    }

    /// Only a bound lookup can enter local admission.
    pub fn into_local(self) -> Result<LocalTarget, crate::dispatch::Refusal> {
        match self.identity.0 {
            Selection::Local {
                registration,
                tier,
                instance,
            } => Ok(LocalTarget {
                address: registration,
                tier,
                instance,
                backing: self.backing,
            }),
            Selection::Placement(_) => Err(crate::dispatch::Refusal::Forbidden),
        }
    }
}

/// The exact generation, optional resident constraint and backing of a
/// consumed dispatch right. No API converts this back into a fresh lookup.
pub struct LocalTarget {
    address: Arc<RegistrationIdentity>,
    tier: CodeTier,
    instance: Option<InstanceId>,
    backing: Arc<LookupBacking>,
}

/// Correlate a charge with a lookup without extending its registration pin.
pub(crate) struct DispatchBinding(std::sync::Weak<LookupBacking>);

impl LocalTarget {
    /// Attribute the admission decision even when dispatch is refused.
    pub fn identity(&self) -> &Arc<RegistrationIdentity> {
        &self.address
    }

    pub(crate) fn matches(&self, binding: &DispatchBinding) -> bool {
        binding.0.ptr_eq(&Arc::downgrade(&self.backing))
    }

    /// The exact deployment to match, even during a rollout.
    pub fn revision(&self) -> &Revision {
        &self.address.revision
    }
    /// Owner against which the engine checks this submission.
    pub fn tenant(&self) -> &str {
        &self.address.application.owner
    }
    /// Compilation tier retained from route lookup.
    pub fn tier(&self) -> CodeTier {
        self.tier
    }
    /// An explicit instance rules out fresh activation on a miss.
    pub fn instance(&self) -> Option<InstanceId> {
        self.instance
    }
    /// Engine lookup key for the held generation.
    pub fn registration(&self) -> RegistrationId {
        self.address.id
    }
}

/// Which compiled artifact a version is served from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeTier {
    /// Fast compilation tier used for interactive iteration.
    Fast,
    /// Optimized tier used for installed deployments.
    Optimized,
}

/// Local request correlation, issued before routing and independent of
/// the execution attempt, trace parent and any client-supplied IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(u128);

impl RequestId {
    /// HTTP observations can still be correlated if admission is unavailable.
    pub fn issue() -> Self {
        Self(rand::random())
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// Process-local dispatch order, including background turns without
/// an invocation ID. It also orders queued starts returned under pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DispatchToken(u64);

impl DispatchToken {
    /// Issue a token at admission. Refuse further work on counter exhaustion.
    pub fn issue() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        issue(&NEXT).map(Self)
    }

    /// Numeric representation used by dispatch logs and spans.
    pub fn sequence(self) -> u64 {
        self.0
    }
}

/// A host incarnation and checked attempt sequence. Neither transport
/// correlation values nor guest-provided IDs are used for attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvocationId {
    incarnation: u64,
    sequence: u64,
}

impl InvocationId {
    /// Allocate the attempt at its source, before looking up a destination.
    pub fn issue() -> Option<Self> {
        use rand::TryRngCore;
        static INCARNATION: OnceLock<Option<u64>> = OnceLock::new();
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let incarnation = (*INCARNATION.get_or_init(|| rand::rngs::OsRng.try_next_u64().ok()))?;
        Some(Self {
            incarnation,
            sequence: issue(&NEXT)?,
        })
    }
}

impl fmt::Display for InvocationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}-{:016x}", self.incarnation, self.sequence)
    }
}

/// Values can be correlated without interpreting their representation.
pub trait OpaqueId: Eq + std::hash::Hash + Clone {}
impl OpaqueId for InvocationId {}
impl OpaqueId for Revision {}
impl OpaqueId for InstanceId {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_identity_sequences_never_reissue_an_old_id() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(issue(&counter), Some(u64::MAX - 1));
        assert_eq!(issue(&counter), None);
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(issue(&counter), None);
    }
}

mod runtime;
pub use runtime::RuntimeVersion;

mod sdk;
pub use sdk::{SdkError, SdkRuntime, RUNTIME_MODULE};

/// Identifies immutable private settings, without giving access to their values.
#[derive(Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct SettingsEpoch([u8; 32]);

impl SettingsEpoch {
    /// An in-memory session has no envelope. Its template binds directly
    /// to the epoch captured during project preparation.
    pub fn session_digest(self) -> crate::lifecycle::SettingsDigest {
        crate::lifecycle::SettingsDigest(self.0)
    }
}

impl OpaqueId for SettingsEpoch {}

impl fmt::Debug for SettingsEpoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SettingsEpoch(..)")
    }
}

mod grant;
pub use grant::{
    valid_destination, GuestSettings, HostGrant, InvalidSettings, SettingsError, SettingsSnapshot,
};
