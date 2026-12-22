//! Turn the raw Wasm return into a typed boundary without parsing error text.
use crate::wasm_sandbox::{
    abi::{AbiFault, GuestFailure, GuestTrap},
    api::ExecutionLimit,
    platform::BindingError,
    store::CallEvidence,
};
use isoplane_contracts::guest::status::{PollStatus, TrapCode};

pub(in crate::wasm_sandbox) struct GuestStatus(wasmtime::Result<PollStatus>);

impl GuestStatus {
    /// Collection and absent optional initializers have no status word.
    pub(super) fn decode(value: wasmtime::Result<Option<i64>>) -> Self {
        Self(value.map(|word| match word {
            Some(word) => PollStatus::decode(word as u64),
            None => PollStatus::Done { response: 0 },
        }))
    }

    /// Preserve the ABI's unknown-tag rule, including its trap payload.
    /// Diagnostics are materialized after the occupied interval has closed.
    pub(in crate::wasm_sandbox) fn classify(
        self,
        evidence: &CallEvidence,
    ) -> (PollStatus, Option<GuestFailure>) {
        // Any host read after a mapping failure may have observed substitute
        // bytes. Nothing computed from those bytes can be committed.
        if evidence.storage_failed {
            return Self::failure(GuestFailure {
                kind: GuestTrap::StorageFault,
                message: "mapped guest storage unavailable".into(),
            });
        }

        match self.0 {
            Ok(status @ PollStatus::Trapped { code }) => {
                let kind = match code {
                    TrapCode::Panic => GuestTrap::GuestPanic,
                    TrapCode::OutOfMemory => GuestTrap::OutOfMemory,
                    TrapCode::CapabilityViolation => GuestTrap::Capability,
                    TrapCode::Protocol => GuestTrap::InvalidStatus,
                    TrapCode::Unknown => GuestTrap::Wasm,
                };
                (
                    status,
                    Some(GuestFailure {
                        kind,
                        message: format!("guest returned trapped({code:?})"),
                    }),
                )
            }
            Ok(status) => (status, None),
            Err(error) => Self::failure(classify(evidence, &error)),
        }
    }

    fn failure(error: GuestFailure) -> (PollStatus, Option<GuestFailure>) {
        (
            PollStatus::Trapped {
                code: error.kind.code(),
            },
            Some(error),
        )
    }
}

fn classify(evidence: &CallEvidence, err: &wasmtime::Error) -> GuestFailure {
    if let Some(stop) = evidence.timing.interruption {
        let kind = match stop.limit() {
            ExecutionLimit::Occupancy => GuestTrap::Occupancy,
            ExecutionLimit::Wall => GuestTrap::Wall,
        };
        return GuestFailure {
            kind,
            message: stop.to_string(),
        };
    }

    if err
        .downcast_ref::<crate::wasm_sandbox::entry::clock::OccupancyClockUnavailable>()
        .is_some()
    {
        return GuestFailure {
            kind: GuestTrap::ClockFailure,
            message: "host occupancy clock unavailable".into(),
        };
    }
    if let Some(fault) = err.downcast_ref::<AbiFault>() {
        return GuestFailure {
            kind: fault.kind(),
            message: fault.to_string(),
        };
    }
    if let Some(error) = err.downcast_ref::<BindingError>() {
        let kind = match error {
            BindingError::Unsupported(_) => GuestTrap::Capability,
            BindingError::InvalidRequest(_) => GuestTrap::InvalidStatus,
            BindingError::Entropy(_) => GuestTrap::Wasm,
        };
        return GuestFailure {
            kind,
            message: error.to_string(),
        };
    }
    if evidence.growth_refused {
        return GuestFailure {
            kind: GuestTrap::OutOfMemory,
            message: format!(
                "linear memory growth refused at the configured memory ceiling: {err}"
            ),
        };
    }

    if let Some(t) = err.downcast_ref::<wasmtime::Trap>() {
        use wasmtime::Trap as T;
        let kind = match t {
            T::UnreachableCodeReached => GuestTrap::GuestPanic,
            T::MappedStorageFault => GuestTrap::StorageFault,
            T::AllocationTooLarge => GuestTrap::OutOfMemory,
            T::StackOverflow
            | T::MemoryOutOfBounds
            | T::HeapMisaligned
            | T::TableOutOfBounds
            | T::IndirectCallToNull
            | T::BadSignature
            | T::IntegerOverflow
            | T::IntegerDivisionByZero
            | T::BadConversionToInteger
            | T::NullReference
            | T::ArrayOutOfBounds
            | T::CastFailure
            | T::AtomicWaitNonSharedMemory => GuestTrap::SandboxFault,
            _ => GuestTrap::Wasm,
        };
        return GuestFailure {
            kind,
            message: format!("{err}"),
        };
    }

    GuestFailure {
        kind: GuestTrap::Wasm,
        message: format!("{err:#}"),
    }
}
