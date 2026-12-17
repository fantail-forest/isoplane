use super::CaptureError;
use crate::wasm_sandbox::RemainingBudget;
use isoplane_contracts::capacity::InitializationLimits;
use std::time::Duration;

/// Round a sub-millisecond wall remainder up only for entry. Callers
/// check again at the return boundary using the unrounded deadline.
pub fn remaining_budget(
    request: &InitializationLimits,
    spent_ns: u64,
    elapsed: Duration,
) -> Result<RemainingBudget, CaptureError> {
    if request.occupancy_ms == 0 || request.wall_ms == 0 {
        return Err(CaptureError::InvalidRequest(
            "initialization limits must be positive",
        ));
    }
    let remaining = Duration::from_millis(u64::from(request.wall_ms))
        .checked_sub(elapsed)
        .filter(|remaining| !remaining.is_zero())
        .ok_or(CaptureError::Deadline)?;
    if spent_ns >= u64::from(request.occupancy_ms) * 1_000_000 {
        return Err(CaptureError::Budget { completion: None });
    }
    Ok(RemainingBudget {
        occupancy_ms: request.occupancy_ms,
        slice_wall_ms_cap: u32::try_from(
            remaining
                .as_nanos()
                .div_ceil(Duration::from_millis(1).as_nanos()),
        )
        .unwrap_or(u32::MAX),
        spent_ns,
    })
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn request() -> InitializationLimits {
        InitializationLimits {
            occupancy_ms: 50,
            wall_ms: 100,
            log_bytes: 0,
        }
    }

    #[test]
    fn a_wake_receives_only_the_remaining_budget() {
        let request = request();
        let initial = remaining_budget(&request, 0, Duration::ZERO).unwrap();
        let wake = remaining_budget(&request, 7_000_000, Duration::from_millis(75)).unwrap();
        assert_eq!(
            initial.slice_wall_ms_cap, 100,
            "the initial slice must not extend its deadline"
        );
        assert_eq!(
            wake.slice_wall_ms_cap, 25,
            "host waits must reduce the next wall budget"
        );
        assert_eq!(
            wake.spent_ns, 7_000_000,
            "Occupancy consumed before a wait must remain charged"
        );
        assert_eq!(
            wake.occupancy_ms, initial.occupancy_ms,
            "waking must retain the original total occupancy budget"
        );
    }

    #[test]
    fn completion_at_or_after_the_initialization_deadline_is_refused() {
        for elapsed in [Duration::from_millis(100), Duration::from_millis(101)] {
            assert!(
                matches!(
                    remaining_budget(&request(), 0, elapsed),
                    Err(CaptureError::Deadline)
                ),
                "a wake or final completion cannot extend the initialization deadline"
            );
        }
    }

    #[test]
    fn submillisecond_remainder_is_rounded_up_only_for_the_engine_slice() {
        let budget = remaining_budget(&request(), 0, Duration::from_micros(99_500)).unwrap();
        assert_eq!(
            budget.slice_wall_ms_cap, 1,
            "the engine must receive a positive cap for a fractional remaining millisecond"
        );
    }
}
