use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// One immutable deployment of an application, including its captured settings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Revision {
    pub app: String,
    pub version: String,
}

impl Revision {
    pub fn new(app: impl Into<String>, version: impl Into<String>) -> Self {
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
            address: LocalAddress {
                app: revision.app,
                version: revision.version,
                tenant,
                tier,
                registration: self.id(),
            },
            acquire: Arc::new(acquire),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalAddress {
    pub app: String,
    pub version: String,
    pub tenant: String,
    pub tier: CodeTier,
    pub registration: RegistrationId,
}

/// The trusted destination held by a local publisher.
#[derive(Clone)]
pub struct RegistrationTarget {
    address: LocalAddress,
    acquire: Arc<dyn Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync>,
}

impl std::ops::Deref for RegistrationTarget {
    type Target = LocalAddress;
    fn deref(&self) -> &LocalAddress {
        &self.address
    }
}

impl fmt::Debug for RegistrationTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.address.fmt(f)
    }
}

impl RegistrationTarget {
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
                backing: Arc::new((backing, registration)),
            },
        })
    }
}

/// A single dispatch right. Its delivery lease alone cannot start work.
pub struct InvocationTarget {
    local: LocalTarget,
}

impl InvocationTarget {
    /// Each successful lookup creates a distinct allocation enclosing its
    /// backing leases, including for repeated lookups of one registration.
    pub(crate) fn binding(&self) -> DispatchBinding {
        DispatchBinding(Arc::downgrade(&self.local.backing))
    }

    /// Retain backing independently of the execution permit.
    pub fn retain(&self) -> Arc<dyn Send + Sync> {
        self.local.backing.clone()
    }

    pub fn app(&self) -> &str {
        self.local.app()
    }
    pub fn version(&self) -> &str {
        self.local.version()
    }
    pub fn tenant(&self) -> &str {
        self.local.tenant()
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
    address: LocalAddress,
    instance: Option<InstanceId>,
    backing: Arc<dyn Send + Sync>,
}

/// Correlate a charge with a lookup without extending its registration pin.
pub(crate) struct DispatchBinding(std::sync::Weak<dyn Send + Sync>);

impl LocalTarget {
    pub(crate) fn matches(&self, binding: &DispatchBinding) -> bool {
        binding.0.ptr_eq(&Arc::downgrade(&self.backing))
    }

    pub fn app(&self) -> &str {
        &self.address.app
    }
    pub fn version(&self) -> &str {
        &self.address.version
    }
    pub fn tenant(&self) -> &str {
        &self.address.tenant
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

/// Identifies immutable private settings, without giving access to their values.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SettingsIdentity(pub [u8; 32]);

impl OpaqueId for SettingsIdentity {}

impl fmt::Debug for SettingsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SettingsIdentity(..)")
    }
}

mod grant;
pub use grant::{
    valid_destination, GuestSettings, HostGrant, InvalidSettings, SettingsError, SettingsSnapshot,
};
