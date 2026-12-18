use serde::{Deserialize, Serialize};

/// The sandbox publishes these transitions. The status API reports
/// population counts without retaining a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleTier {
    /// Executing on a pool thread.
    Hot,
    /// Empty stack, futures pending, memory resident.
    Parked,
    /// No resumable sandbox state is retained.
    Discarded,
}

impl LifecycleTier {
    pub const ALL: &'static [LifecycleTier] = &[
        LifecycleTier::Hot,
        LifecycleTier::Parked,
        LifecycleTier::Discarded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LifecycleTier::Hot => "hot",
            LifecycleTier::Parked => "parked",
            LifecycleTier::Discarded => "discarded",
        }
    }

    /// Whether an instance in this tier occupies linear memory.
    pub fn is_resident(self) -> bool {
        matches!(self, LifecycleTier::Hot | LifecycleTier::Parked)
    }
}

impl std::fmt::Display for LifecycleTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
