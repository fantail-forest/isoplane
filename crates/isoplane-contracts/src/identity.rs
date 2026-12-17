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

/// A resolved route: which app version this request dispatch runs against, and under
/// what policy.
#[derive(Debug, Clone)]
pub struct InvocationTarget {
    pub app: String,
    pub version: String,
    pub tenant: String,
    pub tier: CodeTier,
}

/// Which compiled artifact a version is served from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeTier {
    Fast,
    Optimized,
}

/// A single submission, unique across engines in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvocationId(pub u64);

/// Values can be correlated without interpreting their representation.
pub trait OpaqueId: Eq + std::hash::Hash + Clone {}
impl OpaqueId for InvocationId {}
impl OpaqueId for Revision {}
impl OpaqueId for InstanceId {}
