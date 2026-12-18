use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// The same application competes for the same admission capacity while
/// its old and new deployments overlap. Only registration binds this key.
/// Sources can compare it without interpreting the publisher's namespace.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ApplicationId {
    owner: Arc<str>,
    name: Arc<str>,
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
    pub app: String,
    pub version: DeploymentId,
}

impl Revision {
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
pub struct BaselineId(pub [u8; 32]);

/// Process-local identity allocated for an application instance.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct InstanceId(pub u64);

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

/// Only the owner of an installed generation can publish a destination
/// for it. Knowing the numeric correlation ID grants no dispatch rights.
pub struct RegistrationAuthority(RegistrationId);

impl RegistrationAuthority {
    pub fn issue() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        issue(&NEXT).map(|n| Self(RegistrationId(n)))
    }

    pub fn id(&self) -> RegistrationId {
        self.0
    }

    /// Each lookup checks the generation fence and obtains a new hold. A
    /// publisher can retain this address without preventing retirement.
    pub fn publish(
        &self,
        tenant: String,
        revision: Revision,
        tier: CodeTier,
        acquire: impl Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync + 'static,
    ) -> RegistrationTarget {
        RegistrationTarget {
            address: Arc::new(LocalAddress {
                application: ApplicationId {
                    owner: tenant.into(),
                    name: revision.app.as_str().into(),
                },
                revision,
                tier,
                registration: self.id(),
            }),
            acquire: Arc::new(acquire),
        }
    }
}

struct LocalAddress {
    application: ApplicationId,
    revision: Revision,
    tier: CodeTier,
    registration: RegistrationId,
}

/// A trusted local publisher can verify the owner before exposing routes.
/// The source receives only the resulting one-shot invocation target.
#[derive(Clone)]
pub struct RegistrationTarget {
    address: Arc<LocalAddress>,
    acquire: Arc<dyn Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync>,
}

impl fmt::Debug for RegistrationTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrationTarget")
            .field("revision", self.revision())
            .field("tier", &self.address.tier)
            .field("registration", &self.id())
            .finish_non_exhaustive()
    }
}

impl RegistrationTarget {
    pub fn id(&self) -> RegistrationId {
        self.address.registration
    }

    pub fn tenant(&self) -> &str {
        &self.address.application.owner
    }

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
        let registration = (self.acquire)()?;
        Some(InvocationTarget {
            local: LocalTarget {
                address: self.address.clone(),
                instance,
                backing: Arc::new(LookupBacking {
                    _route: backing,
                    _registration: registration,
                }),
            },
        })
    }
}

/// The route and its registration are released together when both execution
/// and transport have finished. Each successful lookup allocates its own pair.
struct LookupBacking {
    _route: Arc<dyn Send + Sync>,
    _registration: Arc<dyn Send + Sync>,
}

/// A read-only hold on the selected generation through body end. It cannot
/// mint a dispatch right or recover either provider's underlying lease.
#[must_use = "dropping this lease releases the delivery hold on the route"]
pub struct DeliveryLease {
    _backing: Arc<LookupBacking>,
}

/// A single dispatch right. Its delivery lease alone cannot start work.
pub struct InvocationTarget {
    local: LocalTarget,
}

impl InvocationTarget {
    pub(crate) fn binding(&self) -> DispatchBinding {
        DispatchBinding(Arc::downgrade(&self.local.backing))
    }

    /// Retain backing independently of the execution permit.
    pub fn retain(&self) -> DeliveryLease {
        DeliveryLease {
            _backing: self.local.backing.clone(),
        }
    }

    pub fn application(&self) -> &ApplicationId {
        &self.local.address.application
    }
    pub fn revision(&self) -> &Revision {
        self.local.revision()
    }
    pub fn tier(&self) -> CodeTier {
        self.local.tier()
    }
    pub fn instance(&self) -> Option<InstanceId> {
        self.local.instance()
    }
    pub fn registration(&self) -> RegistrationId {
        self.local.registration()
    }

    /// Consuming the lookup result is the only way into local admission.
    pub fn into_local(self) -> LocalTarget {
        self.local
    }
}

/// The exact generation, optional resident constraint and backing of a
/// consumed dispatch right. No API converts this back into a fresh lookup.
pub struct LocalTarget {
    address: Arc<LocalAddress>,
    instance: Option<InstanceId>,
    backing: Arc<LookupBacking>,
}

/// Correlate a charge with a lookup without extending its registration pin.
pub(crate) struct DispatchBinding(std::sync::Weak<LookupBacking>);

impl LocalTarget {
    pub(crate) fn matches(&self, binding: &DispatchBinding) -> bool {
        binding.0.ptr_eq(&Arc::downgrade(&self.backing))
    }

    pub fn revision(&self) -> &Revision {
        &self.address.revision
    }
    pub fn tenant(&self) -> &str {
        &self.address.application.owner
    }
    pub fn tier(&self) -> CodeTier {
        self.address.tier
    }
    pub fn instance(&self) -> Option<InstanceId> {
        self.instance
    }
    pub fn registration(&self) -> RegistrationId {
        self.address.registration
    }
}

/// Which compiled artifact a version is served from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeTier {
    Fast,
    Optimized,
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
