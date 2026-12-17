use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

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

static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

impl InstanceId {
    pub fn alloc() -> Self {
        InstanceId(NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed))
    }
}

/// A registration generation cannot be reused after retirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegistrationId(u64);

impl OpaqueId for RegistrationId {}

impl RegistrationId {
    /// Reserve a fresh generation. Refuse wraparound even with retired registrations.
    pub fn issue() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .ok()
        .map(Self)
    }
}

/// The trusted destination held by a local publisher.
#[derive(Debug, Clone)]
pub struct LocalTarget {
    pub app: String,
    pub version: String,
    pub tenant: String,
    pub tier: CodeTier,
    pub registration: RegistrationId,
}

impl LocalTarget {
    /// Issue one right and hold the selected publisher's backing through delivery.
    pub fn pin(&self, backing: std::sync::Arc<dyn Send + Sync>) -> InvocationTarget {
        InvocationTarget {
            local: self.clone(),
            backing,
        }
    }
}

/// A single dispatch right. The delivery lease alone cannot dispatch another request.
pub struct InvocationTarget {
    local: LocalTarget,
    backing: std::sync::Arc<dyn Send + Sync>,
}

impl InvocationTarget {
    /// Retain the route independently of the execution permit.
    pub fn retain(&self) -> std::sync::Arc<dyn Send + Sync> {
        self.backing.clone()
    }
}

impl InvocationTarget {
    /// Trusted attribution, independent of the HTTP authority.
    pub fn app(&self) -> &str {
        &self.local.app
    }
    pub fn version(&self) -> &str {
        &self.local.version
    }
    pub fn tenant(&self) -> &str {
        &self.local.tenant
    }
    pub fn tier(&self) -> CodeTier {
        self.local.tier
    }
    pub fn registration(&self) -> RegistrationId {
        self.local.registration
    }
}

/// Which compiled artifact a version is served from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeTier {
    Fast,
    Optimized,
}

/// A single submission, unique across engines in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvocationId(u64);

impl InvocationId {
    /// Allocate the attempt at its source, before looking up a destination.
    pub fn issue() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .ok()
        .map(Self)
    }
}

impl fmt::Display for InvocationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Values can be correlated without interpreting their representation.
pub trait OpaqueId: Eq + std::hash::Hash + Clone {}
impl OpaqueId for InvocationId {}
impl OpaqueId for Revision {}
impl OpaqueId for InstanceId {}

/// An immutable identity recorded in a prepared application's receipt.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct DeploymentId(pub String);

impl OpaqueId for DeploymentId {}
