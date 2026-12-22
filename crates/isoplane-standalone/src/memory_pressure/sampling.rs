use super::ReclamationConfig;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;

/// A quantity of host memory in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct MemoryBytes(pub(super) u64);

/// Available memory and capacity after applying host and container limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MemorySample {
    /// Headroom before either the host or a visible cgroup exhausts memory.
    pub(super) available: MemoryBytes,
    /// The smallest host or visible cgroup memory capacity.
    pub(super) total: MemoryBytes,
}

/// Failure to obtain a trustworthy memory sample.
#[derive(Debug, thiserror::Error)]
pub(super) enum MemoryPressureError {
    /// A required kernel interface could not be read.
    #[error("cannot read memory pressure interface {path}: {source}")]
    Read {
        /// Interface whose read failed.
        path: PathBuf,
        /// Underlying filesystem error.
        source: std::io::Error,
    },
    /// Kernel data could not be interpreted safely.
    #[error("invalid memory pressure interface {path}: {reason}")]
    Invalid {
        /// Interface containing invalid data.
        path: PathBuf,
        /// Interpretation that failed.
        reason: &'static str,
    },
    /// The host's memory accounting interface is unsupported.
    #[error("memory pressure sampling is unsupported: {0}")]
    Unsupported(&'static str),
}

/// Supplies host-wide memory pressure without exposing platform mechanisms.
pub(super) trait MemoryPressureSource: Send + Sync {
    /// Reads a fresh sample, returning an error rather than invented headroom.
    fn sample(&self) -> Result<MemorySample, MemoryPressureError>;
}

/// Samples the running host and the process's effective container limits.
#[derive(Debug, Default)]
pub(super) struct SystemMemoryPressure;

impl MemoryPressureSource for SystemMemoryPressure {
    fn sample(&self) -> Result<MemorySample, MemoryPressureError> {
        #[cfg(target_os = "linux")]
        {
            linux::sample(&|path| std::fs::read_to_string(path))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(MemoryPressureError::Unsupported(
                "requires Linux procfs and cgroup v2",
            ))
        }
    }
}

impl MemorySample {
    /// Whether this sample calls for reclaiming, including recovery hysteresis.
    pub(super) fn pressure_requested(self, policy: ReclamationConfig, reclaiming: bool) -> bool {
        let threshold = if reclaiming {
            policy.recover_above_percent
        } else {
            policy.reclaim_below_percent
        };
        self.total.0 == 0
            || u128::from(self.available.0) * 100 < u128::from(self.total.0) * u128::from(threshold)
    }
}
