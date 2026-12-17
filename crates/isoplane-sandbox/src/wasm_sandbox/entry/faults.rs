use crate::wasm_sandbox::entry::limits::TrapKind;
use crate::wasm_sandbox::store::context::{
    AllocFailed, BudgetExceeded, GuestAbort, Kill, Reentrancy, WallCapExceeded,
};
use crate::wasm_sandbox::store::LiveState;
use crate::wasm_sandbox::TrapInfo;
use isoplane_contracts::guest::status::TrapCode;

/// The engine's own reasons are recorded in the store rather than recovered
/// from the error chain, so budget kills and capability violations are
/// classified exactly instead of by matching wasmtime's message strings.
pub(crate) fn classify(live: &LiveState, err: &wasmtime::Error) -> TrapInfo {
    let d = live.store.data();

    if let Some(kill) = d.kill {
        let kind = TrapKind::BudgetExceeded;
        let message = match kill {
            Kill::OccupancyHard => err
                .downcast_ref::<BudgetExceeded>()
                .map(|b| b.to_string())
                .unwrap_or_else(|| "occupancy budget exceeded".into()),
            Kill::Wall => err
                .downcast_ref::<WallCapExceeded>()
                .map(|w| format!("{w} (per-slice elapsed-time cap)"))
                .unwrap_or_else(|| "wall-clock backstop tripped".into()),
        };
        return TrapInfo { kind, message };
    }

    if err
        .downcast_ref::<crate::wasm_sandbox::entry::clock::OccupancyClockUnavailable>()
        .is_some()
    {
        return TrapInfo {
            kind: TrapKind::OccupancyClockUnavailable,
            message: "host occupancy clock unavailable".into(),
        };
    }
    if let Some(v) = err.downcast_ref::<crate::wasm_sandbox::store::context::CapabilityViolation>()
    {
        return TrapInfo {
            kind: TrapKind::CapabilityViolation,
            message: v.to_string(),
        };
    }
    if let Some(a) = err.downcast_ref::<GuestAbort>() {
        return TrapInfo {
            kind: TrapKind::GuestPanic,
            message: a.to_string(),
        };
    }
    if let Some(a) = err.downcast_ref::<AllocFailed>() {
        return TrapInfo {
            kind: TrapKind::OutOfMemory,
            message: a.to_string(),
        };
    }
    if let Some(r) = err.downcast_ref::<Reentrancy>() {
        return TrapInfo {
            kind: TrapKind::Other,
            message: r.to_string(),
        };
    }
    if d.limits.oom {
        return TrapInfo {
            kind: TrapKind::OutOfMemory,
            message: format!(
                "linear memory growth refused at the configured memory ceiling: {err}"
            ),
        };
    }

    if let Some(t) = err.downcast_ref::<wasmtime::Trap>() {
        use wasmtime::Trap as T;
        let kind = match t {
            // An epoch deadline with no recorded reason was reached outside a
            // slice; still a budget kill from the tenant's point of view.
            T::Interrupt | T::OutOfFuel => TrapKind::BudgetExceeded,
            T::UnreachableCodeReached => TrapKind::GuestPanic,
            T::MappedStorageFault => TrapKind::StorageFault,
            T::AllocationTooLarge => TrapKind::OutOfMemory,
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
            | T::AtomicWaitNonSharedMemory => TrapKind::Sandbox,
            _ => TrapKind::Other,
        };
        return TrapInfo {
            kind,
            message: format!("{err}"),
        };
    }

    TrapInfo {
        kind: TrapKind::Other,
        message: format!("{err:#}"),
    }
}

pub(crate) fn trap_kind_of_code(c: TrapCode) -> TrapKind {
    match c {
        TrapCode::Panic => TrapKind::GuestPanic,
        TrapCode::OutOfMemory => TrapKind::OutOfMemory,
        TrapCode::CapabilityViolation => TrapKind::CapabilityViolation,
        TrapCode::Protocol | TrapCode::Unknown => TrapKind::Other,
    }
}

pub(crate) fn trap_code_of_kind(k: TrapKind) -> TrapCode {
    match k {
        TrapKind::GuestPanic => TrapCode::Panic,
        TrapKind::OutOfMemory => TrapCode::OutOfMemory,
        TrapKind::CapabilityViolation => TrapCode::CapabilityViolation,
        TrapKind::BudgetExceeded
        | TrapKind::Discarded
        | TrapKind::Sandbox
        | TrapKind::OccupancyClockUnavailable
        | TrapKind::StorageFault
        | TrapKind::Other => TrapCode::Unknown,
    }
}
