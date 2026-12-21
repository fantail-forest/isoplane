//! The slice executor owns one budget from claim through the last epoch
//! check. A parked dispatch resumes with its cumulative occupancy.
use crate::wasm_sandbox::api::{Interruption, RemainingBudget};
use std::time::Instant;

pub(in crate::wasm_sandbox) struct SliceMeter {
    start_ns: u64,
    wall_start: Instant,
    budget: RemainingBudget,
    interruption: Option<Interruption>,
    grace_at_ns: Option<u64>,
    #[cfg(feature = "rust-guests")]
    deferred: bool,
}

impl SliceMeter {
    pub(in crate::wasm_sandbox) fn new(
        start_ns: u64,
        wall_start: Instant,
        budget: RemainingBudget,
    ) -> Self {
        Self {
            start_ns,
            wall_start,
            budget,
            interruption: None,
            grace_at_ns: None,
            #[cfg(feature = "rust-guests")]
            deferred: false,
        }
    }

    /// Check the hard deadline first. A late tick or a pinned runtime
    /// critical section cannot extend the end of the grace interval.
    pub(in crate::wasm_sandbox) fn check(
        &mut self,
        now_ns: u64,
        enter_grace: impl FnOnce(),
    ) -> Result<(), Interruption> {
        let occupancy_ns = self
            .budget
            .spent_ns
            .saturating_add(now_ns.saturating_sub(self.start_ns));
        let budget_ns = self.budget.budget_ns();
        let grace_ns = self.budget.grace_ns();
        if occupancy_ns >= budget_ns.saturating_add(grace_ns) {
            return self.stop(Interruption::Occupancy {
                occupancy_ns,
                budget_ns,
                grace_ns,
            });
        }
        let due = occupancy_ns >= budget_ns && self.grace_at_ns.is_none();
        #[cfg(feature = "rust-guests")]
        let due = due && !self.deferred;
        if due {
            enter_grace();
            self.grace_at_ns = Some(occupancy_ns);
        }
        let wall_ns = self.wall_start.elapsed().as_nanos() as u64;
        if wall_ns >= u64::from(self.budget.slice_wall_ms_cap) * 1_000_000 {
            return self.stop(Interruption::Wall { wall_ns });
        }
        Ok(())
    }

    fn stop(&mut self, reason: Interruption) -> Result<(), Interruption> {
        Err(*self.interruption.get_or_insert(reason))
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn defer_grace(&mut self, deferred: bool) {
        self.deferred = deferred;
    }

    pub(in crate::wasm_sandbox) fn interruption(&self) -> Option<Interruption> {
        self.interruption
    }

    pub(in crate::wasm_sandbox) fn grace_at_ns(&self) -> Option<u64> {
        self.grace_at_ns
    }
}
