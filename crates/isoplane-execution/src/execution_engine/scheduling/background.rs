use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::{SliceEntry, WasmSandbox};

use super::SliceScheduler;
use crate::execution_engine::completion::{InvocationCompletion, TurnRecovery};
use crate::execution_engine::{operations, state::ExecutionLease};

#[cfg(test)]
use crate::execution_engine::instances::fixtures::LifecycleTier;
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use super::Visit;
#[cfg(test)]
use crate::execution_engine::{admission::fixtures::RequestRoute, ExecutionConfig};

impl SliceScheduler {
    pub(super) fn schedule_remaining(&self, execution: &ExecutionLease<'_>) {
        if !execution.can_continue() {
            return;
        }
        if self.has_starts(execution.id()) || self.has_runnable(execution.id()) {
            self.ready.push_wake(&execution.wake_handle());
        }
        execution.background().schedule(&self.tasks);
    }

    pub(super) fn run_background(
        self: &Arc<Self>,
        execution: &ExecutionLease<'_>,
        recovery: &mut Option<TurnRecovery>,
    ) -> bool {
        let Some(plan) = self.instances.plan_background(execution, self.wall_cap) else {
            return false;
        };
        let Some(permit) = self.claim_pending(execution) else {
            return true;
        };
        let Some((guard, owner, budget)) =
            plan.enter(permit, InvocationCompletion::background_owner)
        else {
            return false;
        };
        owner.acquired(execution.id(), "background");
        *recovery = Some(TurnRecovery::active(&owner));
        owner.add_thread_wait(execution.background().begin_turn());
        execution
            .wakes()
            .selected(operations::Selection::Background);
        self.ready.note_dispatch();
        execution.start_background();
        owner.in_scope(|| {
            let ready = self
                .operations
                .next(execution.id(), operations::Selection::Background)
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
                .settle(&self.instances.settlement(execution), Ok((&owner, outcome)));
            execution.report_background();
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::fixtures::{app, executor, http};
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
                    || executor.idle_instances(&module) == Some(1) && !slot.background().ready(),
                    Duration::from_secs(10)
                ),
                "the instance must be idle before request {id}"
            );
            slot.background().request();
            executor
                .scheduler
                .schedule_remaining(&slot.lock_execution());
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
            let Visit::Dispatch(job) = executor.scheduler.ready.pop(0).expect("request") else {
                panic!("request job");
            };
            executor.scheduler.run_dispatch(*job);
            executor.scheduler.ready.job_done(0);
            let slot = executor
                .slot(response.recv().expect("response").instance)
                .expect("warm instance");
            slot.background().request();
            let execution = slot.lock_execution();
            assert!(executor.scheduler.run_background(&execution, &mut None));
            assert_eq!(
                executor.counters().dispatch_outcomes(),
                std::collections::BTreeMap::from([(("success", 200), 1), ((reason, status), 1)]),
                "the request and the background work each end once, the work with its failure"
            );
            if reason == "budget_exit" {
                assert_eq!(executor.meters(&module).unwrap().budget_exits(), 1);
                assert!(slot.background().consumed_ns() > 123);
            }
            assert_eq!(slot.state(), LifecycleTier::Parked);
            drop(execution);
            executor.shutdown_blocking();
        }
    }
}
