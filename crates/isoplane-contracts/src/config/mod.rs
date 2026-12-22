#[cfg(feature = "host")]
mod allowlist;
mod lifecycle;
mod limits;
mod manifest;
mod memory;

#[cfg(feature = "host")]
pub use allowlist::HostAllowlist;
pub use lifecycle::LifecycleTier;
#[cfg(feature = "rust-guests")]
pub use limits::DEFAULT_INLINE_RESPONSE_BYTES;
pub use limits::{Limits, ResourceLimitOverrides, DEFAULT_INSTANCE_OPEN_CONNECTIONS};
pub use manifest::{AppManifest, Bindings};
pub use memory::{
    memory_ceiling_bytes, GuestMemoryBytes, InvalidGuestMemory, WASM32_MEMORY_MAX_BYTES,
};

mod validation;
pub use validation::{
    ValidationLimits, DEFAULT_COMPILER_STACK_BYTES, DEFAULT_CORE_INSTANCE_SIZE_BYTES,
    DEFAULT_MAX_INSTANCES, DEFAULT_MEMORY_GUARD_BYTES, DEFAULT_MEMORY_LIMIT_BYTES,
    DEFAULT_TABLES_PER_MODULE, DEFAULT_TABLE_ELEMENTS, DEFAULT_WASM_STACK_BYTES,
};

/// Default public listener port shared by the standalone and development hosts.
pub const DEFAULT_PROXY_PORT: u16 = 8787;
/// Default port for standalone operator diagnostics.
pub const DEFAULT_ADMIN_PORT: u16 = 8788;

/// Default division of the host's CPUs. Each host decides how to share
/// the asynchronous allowance between its listener and guest I/O.
#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug)]
pub struct WorkerBudget {
    /// Workers available to execute guest code.
    pub execution: usize,
    /// Workers available for asynchronous work.
    pub asynchronous: usize,
}

#[cfg(feature = "host")]
impl WorkerBudget {
    /// Capture the available parallelism once when sizing a host.
    pub fn available() -> Self {
        Self::for_cpus(std::thread::available_parallelism().map_or(1, usize::from))
    }

    /// Every host needs at least one worker of each kind.
    pub fn for_cpus(cpus: usize) -> Self {
        let asynchronous = (cpus / 4).max(1);
        Self {
            execution: cpus.saturating_sub(asynchronous).max(1),
            asynchronous,
        }
    }
}
