use super::CaptureError;
use crate::wasm_sandbox::RemainingBudget;
use isoplane_contracts::capacity::InitializationLimits;
use std::time::Duration;
use tokio::time::Instant;

/// The same absolute deadline bounds both the wait for a worker and the
/// time available on that worker. Copies cannot start a fresh interval.
#[derive(Clone, Copy)]
pub struct InitializationBudget {
    deadline: Instant,
    occupancy_ms: u32,
}

impl InitializationBudget {
    pub fn start(limits: &InitializationLimits) -> Result<Self, CaptureError> {
        if limits.occupancy_ms == 0 || limits.wall_ms == 0 {
            return Err(CaptureError::InvalidRequest(
                "initialization limits must be positive",
            ));
        }
        Ok(Self {
            deadline: Instant::now() + Duration::from_millis(u64::from(limits.wall_ms)),
            occupancy_ms: limits.occupancy_ms,
        })
    }

    pub fn deadline(self) -> Instant {
        self.deadline
    }

    /// Include late reactor charges when closing a completed initializer.
    /// The final guest turn has already met its wall deadline.
    pub fn check_occupancy(self, spent_ns: u64) -> Result<(), CaptureError> {
        if spent_ns >= u64::from(self.occupancy_ms) * 1_000_000 {
            return Err(CaptureError::Budget { completion: None });
        }
        Ok(())
    }

    /// Round up only for entry. Recheck the exact deadline at return.
    pub fn remaining(self, spent_ns: u64) -> Result<RemainingBudget, CaptureError> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CaptureError::Deadline);
        }
        self.check_occupancy(spent_ns)?;
        Ok(RemainingBudget {
            occupancy_ms: self.occupancy_ms,
            slice_wall_ms_cap: u32::try_from(remaining.as_nanos().div_ceil(1_000_000))
                .unwrap_or(u32::MAX),
            spent_ns,
        })
    }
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

    #[tokio::test(start_paused = true)]
    async fn a_wake_receives_only_the_remaining_budget() {
        let budget = InitializationBudget::start(&request()).unwrap();
        let initial = budget.remaining(0).unwrap();
        tokio::time::advance(Duration::from_millis(75)).await;
        let wake = budget.remaining(7_000_000).unwrap();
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

    #[tokio::test(start_paused = true)]
    async fn completion_at_or_after_the_initialization_deadline_is_refused() {
        for elapsed in [Duration::from_millis(100), Duration::from_millis(101)] {
            let budget = InitializationBudget::start(&request()).unwrap();
            tokio::time::advance(elapsed).await;
            assert!(
                matches!(budget.remaining(0), Err(CaptureError::Deadline)),
                "a wake or final completion cannot extend the initialization deadline"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn submillisecond_remainder_is_rounded_up_only_for_the_engine_slice() {
        let limit = InitializationBudget::start(&request()).unwrap();
        tokio::time::advance(Duration::from_micros(99_500)).await;
        let budget = limit.remaining(0).unwrap();
        assert_eq!(
            budget.slice_wall_ms_cap, 1,
            "the engine must receive a positive cap for a fractional remaining millisecond"
        );
    }
}
