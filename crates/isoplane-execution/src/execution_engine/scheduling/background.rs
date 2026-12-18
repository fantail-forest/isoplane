use std::sync::{atomic::Ordering, Arc};

use isoplane_contracts::guest::invocation::{DispatchKind, DispatchRecord};
use isoplane_sandbox::wasm_sandbox::{RemainingBudget, SliceEntry, WasmSandbox};

use super::{workers::IN_FLIGHT, SliceScheduler};
use crate::execution_engine::{
    instances::resident::{LifecycleTier, ResidentInstance},
    operations::{self, INSTANCE_WORK},
    state::InstanceLease,
};

#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use super::Visit;
#[cfg(test)]
use crate::execution_engine::{admission::request::RequestRoute, ExecutionConfig};

impl SliceScheduler {
    pub(in crate::execution_engine) fn schedule_remaining(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
    ) {
        if slot.state() == LifecycleTier::Discarded {
            return;
        }
        if self.has_starts(slot.id) || self.has_runnable(slot) {
            self.queue_wake(slot.clone());
        }
        slot.ctx.background.schedule(&self.tasks);
    }

    /// The caller owns the execution lock, including pool acquisition and release.
    pub(in crate::execution_engine) fn run_background(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
    ) -> bool {
        if !slot.ctx.background.ready() || !slot.state().is_resident() {
            return false;
        }
        let Ok(allowance) = slot.ctx.background.allowance() else {
            return false;
        };
        let entry = self.instances.registration(slot.id);
        let Some(entry) = entry else {
            return false;
        };
        let budget_ms = allowance.as_nanos().div_ceil(1_000_000) as u32;
        let budget = RemainingBudget {
            occupancy_ms: budget_ms,
            slice_wall_ms_cap: self.wall_cap,
            spent_ns: u64::from(budget_ms) * 1_000_000 - allowance.as_nanos() as u64,
        };
        let record = DispatchRecord {
            dispatch_id: INSTANCE_WORK,
            kind: DispatchKind::Background,
            cancel_future: 0,
            occupancy_budget_ms: budget_ms,
            pending_futures_limit: slot.ctx.pending_futures_limit(INSTANCE_WORK),
            now_ms: crate::execution_engine::now_ms(),
        };
        let Some(permit) = self.claim_pending(slot) else {
            return true;
        };
        let Some((guard, owner)) = self.instances.begin_background(slot, &entry, permit, || {
            self.completion
                .background_owner(entry.clone(), &record, budget)
        }) else {
            return false;
        };
        owner.acquired(slot.id, "background");
        self.waited_for_thread(&owner, slot.ctx.background.take_thread_wait());
        self.ready
            .metrics
            .dispatches
            .fetch_add(1, Ordering::Relaxed);
        slot.ctx.background.begin_turn();
        let dispatch = slot
            .ctx
            .start_dispatch(crate::execution_engine::now_ms(), INSTANCE_WORK);
        let observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
            slot.ctx.background.clone();
        dispatch.reactor_attribution.set(&observer);
        IN_FLIGHT.replace(Some(Arc::downgrade(&owner)));
        owner.in_scope(|| {
            let ready = self
                .operations
                .next(slot.id, operations::Selection::Background)
                .and_then(|ticket| match self.operations.take(&guard, &ticket) {
                    operations::OperationRead::Ready(ready) => Some(ready),
                    operations::OperationRead::Stale | operations::OperationRead::Pending => None,
                });
            let empty = isoplane_contracts::guest::result::ResultRecord::Ok(Vec::new());
            let (future, result) = ready
                .as_ref()
                .map_or((0, &empty), |item| (item.future, &item.result));
            owner.begin_slice();
            let outcome = WasmSandbox::run(
                guard,
                SliceEntry::Background {
                    operation: future,
                    result,
                },
                budget,
            );
            self.completion
                .settle(InstanceLease::returned(slot, &owner, outcome));
            slot.ctx.report_background();
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
    use crate::fakes::{FakeBehaviour, Step};
    use isoplane_contracts::guest::status::PollStatus;

    #[test]
    fn a_request_arriving_as_its_idle_instance_starts_background_work_is_served_there() {
        use isoplane_test_support::wait_for;
        let executor = executor(crate::fakes::execution_config("background-placement"));
        let module = app(&executor, "background-placement", FakeBehaviour::done());
        let request = |id| {
            executor
                .dispatch_blocking(
                    &module,
                    RequestRoute::Handler { route: "/".into() },
                    http(id),
                    Duration::from_secs(10),
                )
                .expect("the request completes")
        };
        let first = request(1);
        let slot = executor.slot(first.instance).expect("warm instance");
        for id in 2..=200 {
            assert!(
                wait_for(
                    || executor.idle_instances(&module) == Some(1) && !slot.ctx.background.ready(),
                    Duration::from_secs(10)
                ),
                "the instance must be idle before request {id}"
            );
            slot.ctx.background.request();
            executor.scheduler.schedule_remaining(&slot);
            let result = request(id);
            assert_eq!(
                result.instance, first.instance,
                "request {id} must be served by the idle instance, not one acquired as {}",
                result.acquired
            );
        }
        executor.shutdown_blocking();
    }

    #[test]
    fn background_failures_are_reported_without_discarding_the_instance() {
        for (outcome, reason, status) in [
            (Step::Terminal(PollStatus::Failed), "background_failed", 500),
            (Step::BudgetExit { overage_ns: 123 }, "budget_exit", 503),
            (
                Step::Terminal(PollStatus::Cancelled),
                "background_cancelled",
                499,
            ),
        ] {
            let executor = executor(ExecutionConfig {
                exec_threads: 0,
                ..crate::fakes::execution_config("background-outcome")
            });
            let module = app(
                &executor,
                "background-outcome",
                FakeBehaviour::program([
                    Step::Done {
                        status: 200,
                        body: vec![],
                    },
                    outcome,
                ]),
            );
            let response = executor
                .submit(
                    &module,
                    RequestRoute::Handler { route: "/".into() },
                    http(1),
                )
                .expect("admission");
            let Visit::Dispatch(job) = executor.scheduler.ready().pop(0).expect("request") else {
                panic!("request job");
            };
            executor.scheduler.run_dispatch(*job);
            executor.scheduler.ready().job_done(0);
            let slot = executor
                .slot(response.recv().expect("response").instance)
                .expect("warm instance");
            slot.ctx.background.request();
            let _execution = slot.lock_execution();
            assert!(executor.scheduler.run_background(&slot));
            assert_eq!(
                *executor.metrics_raw().dispatch_outcomes.lock(),
                std::collections::BTreeMap::from([(("success", 200), 1), ((reason, status), 1)]),
                "the request and the background work each end once, the work with its failure"
            );
            if reason == "budget_exit" {
                assert_eq!(executor.meters(&module).unwrap().budget_exits(), 1);
                assert!(slot.ctx.background.consumed_ns() > 123);
            }
            assert_eq!(slot.state(), LifecycleTier::Parked);
            drop(_execution);
            executor.shutdown_blocking();
        }
    }
}
