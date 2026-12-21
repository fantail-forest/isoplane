mod lifecycle;
mod limits;
mod manifest;
mod memory;

pub use lifecycle::LifecycleTier;
#[cfg(feature = "rust-guests")]
pub use limits::DEFAULT_INLINE_RESPONSE_BYTES;
pub use limits::{Limits, ResourceLimitOverrides, DEFAULT_INSTANCE_OPEN_CONNECTIONS};
pub use manifest::{AppManifest, Bindings, HostAllowlist};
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
