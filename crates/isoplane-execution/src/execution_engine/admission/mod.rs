use crate::execution_engine::accounting::statistics::Count;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod fixtures;

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

#[cfg(any(test, feature = "test-util"))]
use super::completion::{InvocationOwner, Receipt};
use isoplane_contracts::{
    dispatch::{Accepted, Cancellation, Invocation, MatchDeadline, Refusal},
    guest::invocation::{DispatchKind, GuestDispatch},
    identity::{DispatchId, LocalTarget},
};
#[cfg(any(test, feature = "test-util"))]
use isoplane_sandbox::wasm_sandbox::DispatchScope;
#[cfg(test)]
use tokio::sync::oneshot;

use super::{
    accounting::{self, statistics::ExecutionMetrics},
    completion::RequestCompletion,
    route_breaker::{RouteBreaker, RouteKeyId},
    scheduling::{InvocationQueue, ScheduledInvocation},
    state::{self, PlacementRequest, RegisteredTargets, TargetMatch, UnstartedInvocation},
};

#[cfg(test)]
use isoplane_contracts::{
    dispatch::InvocationDispatcher,
    identity::{InvocationTarget, Revision},
};

pub(super) struct AdmissionPolicy {
    pub(super) breaker: super::RouteBreakerConfig,
    pub(super) slice_wall_ms_cap: u32,
    pub(super) response_queue_bytes: usize,
}

/// Consume dispatch rights and transfer exactly one unstarted owner into
/// the scheduler. An admission can neither operate a store nor choose a victim.
pub(super) struct InvocationAdmission {
    targets: Arc<dyn RegisteredTargets>,
    queue: Arc<dyn InvocationQueue>,
    breaker: Arc<RouteBreaker>,
    metrics: Arc<ExecutionMetrics>,
    reports: accounting::ExecutionReports,
    tasks: state::tasks::TaskScope,
    requests: RequestCompletion,
    next_dispatch: AtomicU64,
}

impl InvocationAdmission {
    pub(super) fn new(
        policy: AdmissionPolicy,
        targets: Arc<dyn RegisteredTargets>,
        queue: Arc<dyn InvocationQueue>,
        metrics: Arc<ExecutionMetrics>,
        tasks: state::tasks::TaskScope,
        reports: accounting::ExecutionReports,
    ) -> Self {
        Self {
            targets,
            queue,
            metrics,
            reports,
            tasks,
            breaker: RouteBreaker::new(policy.breaker),
            requests: RequestCompletion::new(policy.slice_wall_ms_cap, policy.response_queue_bytes),
            next_dispatch: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub(super) fn breaker(&self) -> &Arc<RouteBreaker> {
        &self.breaker
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn completion_for(
        &self,
        record: &GuestDispatch,
        receipt: Receipt,
    ) -> Result<Arc<InvocationOwner>, accounting::CorrelationExhausted> {
        self.requests.owner(record, receipt)
    }

    pub(super) async fn admit(
        &self,
        target: LocalTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        let identity = target.identity().clone();
        let invocation = work.id;
        let accepted = self.submit(target, work, deadline, cancel);
        self.reports.publish(
            identity,
            isoplane_contracts::observation::ExecutionPhase::Admission {
                invocation,
                decision: accepted.as_ref().map(|_| ()).map_err(|reason| *reason),
            },
        );
        accepted
    }

    fn submit(
        &self,
        target: LocalTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        let deliver = self.tasks.reserve_handoff().ok_or(Refusal::Unavailable)?;
        let generation = match self.targets.resolve(&target) {
            TargetMatch::WrongOwner => return Err(Refusal::Forbidden),
            TargetMatch::Pinned(entry) => Some(entry),
            TargetMatch::Missing => None,
        };
        if cancel.is_cancelled() {
            return Err(Refusal::Cancelled);
        }
        if deadline.expired() {
            return Err(Refusal::Expired);
        }
        let entry = generation.ok_or(Refusal::StaleTarget)?;
        let isoplane_contracts::dispatch::Payload::Http { head, upload } = work.payload;
        let route = head.path.clone();
        let record = self
            .http_with_limits(entry.dispatch_limits(), head.into())
            .ok_or(Refusal::Unavailable)?;
        let placement = PlacementRequest::new(entry, target, work.id, deadline, cancel.clone());
        let (job, accept) = self
            .requests
            .bind(deliver, placement, work.permit, record, upload, cancel)
            .map_err(|_| Refusal::Unavailable)?;
        self.enqueue(route, job)?;
        Ok(accept())
    }

    fn enqueue(&self, raw_path: String, job: Box<UnstartedInvocation>) -> Result<(), Refusal> {
        let key = RouteKeyId::new(job.revision().clone(), raw_path);
        match self.breaker.check(key) {
            Ok(ticket) => job.owner().protect(ticket),
            Err(reason) => {
                self.metrics.count(Count::BreakerRefusal);
                job.reject(reason);
                return Err(reason);
            }
        }
        // This binding is immutable. Only a new submission spends a work
        // permit. Later queue visits recheck the pin and waiting conditions.
        if !job.owner().has_work_permit() {
            job.reject(Refusal::Capacity);
            return Err(Refusal::Capacity);
        }
        self.queue.enqueue(ScheduledInvocation::waiting(job))
    }

    fn http_with_limits(
        &self,
        limits: isoplane_contracts::config::Limits,
        req: isoplane_contracts::guest::HttpRequest,
    ) -> Option<GuestDispatch> {
        // The terminal value is reserved for instance work by the guest ABI.
        let dispatch_id = self
            .next_dispatch
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .ok()?;
        Some(GuestDispatch {
            dispatch_id: DispatchId::from_number(dispatch_id),
            kind: DispatchKind::Http(req),
            cancel_future: isoplane_contracts::identity::OperationId::NONE,
            occupancy_budget_ms: limits.occupancy_ms_per_dispatch,
            pending_futures_limit: limits.pending_futures_per_dispatch,
            now_ms: crate::execution_engine::accounting::wall_millis(),
        })
    }
}

#[cfg(test)]
mod tests;
