//! One vocabulary for failures crossing either side of the guest ABI.
use isoplane_contracts::guest::status::TrapCode;

/// The only part of a failure exposed to a serving caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestTrap {
    InvalidMemory,
    InvalidStatus,
    Capability,
    Reentrant,
    GuestPanic,
    OutOfMemory,
    SandboxFault,
    ClockFailure,
    StorageFault,
    Wasm,
    Occupancy,
    Wall,
    /// A previously claimed store was revoked before consumption.
    Discarded,
}

impl GuestTrap {
    /// The public codes predate the distinction between wall and occupancy.
    pub fn tenant_code(self) -> &'static str {
        match self {
            Self::Occupancy | Self::Wall => "budget_exceeded",
            Self::GuestPanic => "guest_panic",
            Self::SandboxFault => "sandbox_violation",
            Self::OutOfMemory => "out_of_memory",
            Self::Capability => "capability_violation",
            Self::Discarded => "discarded",
            Self::ClockFailure => "occupancy_clock_unavailable",
            Self::StorageFault => "storage_fault",
            Self::Reentrant | Self::InvalidStatus | Self::InvalidMemory | Self::Wasm => "trap",
        }
    }

    pub(super) fn code(self) -> TrapCode {
        match self {
            Self::GuestPanic => TrapCode::Panic,
            Self::OutOfMemory => TrapCode::OutOfMemory,
            Self::Capability => TrapCode::CapabilityViolation,
            Self::InvalidStatus => TrapCode::Protocol,
            _ => TrapCode::Unknown,
        }
    }
}

/// The private diagnostic may contain an abort message. Neither Debug
/// nor a serving response may serialize it.
#[derive(Clone)]
pub struct GuestFailure {
    pub kind: GuestTrap,
    #[cfg(not(any(test, feature = "test-util")))]
    pub(super) message: String,
    #[cfg(any(test, feature = "test-util"))]
    pub message: String,
}

impl std::fmt::Debug for GuestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestFailure")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Raised by the import adapter or by a failed transfer to guest memory.
/// The Wasmtime error retains this type across the synchronous call.
#[derive(Debug, thiserror::Error)]
pub(super) enum AbiFault {
    #[error("capability violation for {import} during initialization")]
    Capability { import: &'static str },
    #[error("guest aborted: {0}")]
    Abort(String),
    #[error("isoplane_alloc({0}) returned 0: guest heap exhausted")]
    Allocation(usize),
    #[error("{0}")]
    InvalidMemory(&'static str),
    #[error("{0}")]
    InvalidStatus(&'static str),
}

impl AbiFault {
    pub(super) fn kind(&self) -> GuestTrap {
        match self {
            Self::Capability { .. } => GuestTrap::Capability,
            Self::Abort(_) => GuestTrap::GuestPanic,
            Self::Allocation(_) => GuestTrap::OutOfMemory,
            Self::InvalidMemory(_) => GuestTrap::InvalidMemory,
            Self::InvalidStatus(_) => GuestTrap::InvalidStatus,
        }
    }
}

/// Check both arithmetic and the complete range before a copy or service effect.
pub(super) fn region(
    pointer: usize,
    length: usize,
    capacity: usize,
) -> Result<std::ops::Range<usize>, AbiFault> {
    pointer
        .checked_add(length)
        .filter(|end| *end <= capacity)
        .map(|end| pointer..end)
        .ok_or(AbiFault::InvalidMemory("buffer is outside linear memory"))
}

mod imports;
pub(super) use imports::DeclaredImport;
pub(super) mod layout;
mod memory;
pub(super) use memory::{ImportContext, Memory, MemoryExports};
