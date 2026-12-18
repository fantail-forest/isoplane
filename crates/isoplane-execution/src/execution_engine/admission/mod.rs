use crate::execution_engine::accounting::statistics::Count;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod fixtures;

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use isoplane_contracts::{
    dispatch::{Accepted, Cancellation, Invocation, MatchDeadline, Refusal},
    guest::invocation::{DispatchKind, DispatchRecord},
    identity::LocalTarget,
};
use isoplane_sandbox::wasm_sandbox::{DispatchScope, RemainingBudget, ReplyStream, UploadReader};
use tokio::sync::oneshot;
use tracing::{instrument::WithSubscriber, Instrument};

use super::{
    accounting::{self, statistics::ExecutionMetrics},
    completion::{InvocationOwner, Receipt, Responder},
    lifecycle::Registration,
    route_breaker::{RouteBreaker, RouteKeyId},
    scheduling::{InvocationQueue, ScheduledInvocation},
    state::{
        self, AdmissionRejection, PlacementRequest, RegisteredTargets, TargetMatch,
        UnstartedInvocation,
    },
    ExecutionConfig,
};

#[cfg(test)]
use isoplane_contracts::{
    dispatch::InvocationDispatcher,
    identity::{InvocationTarget, Revision},
};

/// Consume dispatch rights and transfer exactly one unstarted owner into
/// the scheduler. An admission can neither operate a store nor choose a victim.
pub(super) struct InvocationAdmission {
    targets: Arc<dyn RegisteredTargets>,
    queue: Arc<dyn InvocationQueue>,
    breaker: Arc<RouteBreaker>,
    metrics: Arc<ExecutionMetrics>,
    reports: accounting::ExecutionReports,
    tasks: state::tasks::TaskScope,
    wall_cap: u32,
    response_bytes: usize,
    next_dispatch: AtomicU64,
}

impl InvocationAdmission {
    pub(super) fn new(
        cfg: &ExecutionConfig,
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
            breaker: RouteBreaker::new(cfg.breaker),
            wall_cap: cfg.slice_wall_ms_cap,
            response_bytes: cfg.response_queue_bytes,
            next_dispatch: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub(super) fn breaker(&self) -> &Arc<RouteBreaker> {
        &self.breaker
    }

    pub(super) fn completion_for(
        &self,
        record: &DispatchRecord,
        receipt: Receipt,
    ) -> anyhow::Result<Arc<InvocationOwner>> {
        let entry = receipt.registration();
        let module = entry.revision();
        anyhow::ensure!(
            !entry.tenant().trim().is_empty(),
            "module `{module}` has no tenant identity"
        );
        anyhow::ensure!(
            !module.app.trim().is_empty() && !module.version.as_str().trim().is_empty(),
            "module `{module}` has incomplete app/version identity"
        );
        InvocationOwner::request(
            record,
            RemainingBudget {
                occupancy_ms: record.occupancy_budget_ms,
                slice_wall_ms_cap: self.wall_cap,
                spent_ns: 0,
            },
            receipt,
        )
    }

    pub(super) async fn admit(
        &self,
        target: LocalTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        let revision = target.revision().clone();
        let registration = target.registration();
        let invocation = work.id;
        let accepted = self.submit(target, work, deadline, cancel);
        self.reports.publish(
            registration,
            revision,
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
        // Reserve before checking intake, so cleanup cannot miss a reply
        // handoff between queue admission and registering the response task.
        let delivery = self.tasks.token();
        if self.tasks.stopped() {
            return Err(Refusal::Unavailable);
        }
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
            .http_for(&entry, head.into())
            .ok_or(Refusal::Unavailable)?;
        let (terminal, result) = oneshot::channel();
        let id = work.id;
        let placement = PlacementRequest::new(entry, target, id, deadline, cancel.clone());
        let receipt = Receipt::new(placement, work.permit, terminal);
        let completion = self
            .completion_for(&record, receipt)
            .map_err(|_| Refusal::Unavailable)?;
        let dispatch_id = record.dispatch_id;
        let transport = ReplyStream::new(self.response_bytes);
        let possible = upload.possible;
        let upload = UploadReader::new(upload.into_reader(), possible);
        let (responder, reply) =
            Responder::for_http(transport.clone(), dispatch_id, cancel.clone());
        // Bind the guest endpoints once, before this invocation can wait,
        // change lanes or lend its place. A queued scope contains a lazy reader.
        let scope = DispatchScope::request(dispatch_id, id, Some(upload), Some(transport.clone()));
        let job = Box::new(UnstartedInvocation::new(
            record, completion, responder, scope,
        ));
        self.enqueue(route, job)?;
        let guard = cancel.drop_guard();
        self.tasks.reactor().spawn(
            async move {
                let _delivery = delivery;
                reply.await;
            }
            .instrument(tracing::Span::current())
            .with_current_subscriber(),
        );
        Ok(Accepted::new(
            id,
            async move {
                let reply = transport.exchange().await?;
                guard.disarm();
                Ok(reply)
            },
            result,
        ))
    }

    fn enqueue(&self, raw_path: String, job: Box<UnstartedInvocation>) -> Result<(), Refusal> {
        let key = RouteKeyId::new(job.revision().clone(), raw_path);
        match self.breaker.check(key) {
            Ok(ticket) => job.owner().protect(ticket),
            Err(reason) => {
                self.metrics.count(Count::BreakerRefusal);
                job.reject(AdmissionRejection::Breaker(reason));
                return Err(reason);
            }
        }
        // This binding is immutable. Only a new submission spends a work
        // permit. Later queue visits recheck the pin and waiting conditions.
        if !job.owner().has_work_permit() {
            job.reject(AdmissionRejection::Queue(Refusal::Capacity));
            return Err(Refusal::Capacity);
        }
        self.queue.enqueue(ScheduledInvocation::waiting(job))
    }

    /// Freeze budget and limits from the same generation that issued the pin.
    fn http_for(
        &self,
        entry: &Registration,
        req: isoplane_contracts::guest::HttpRequest,
    ) -> Option<DispatchRecord> {
        self.http_with_limits(entry.limits(), entry.debug_backstop(), req)
    }

    fn http_with_limits(
        &self,
        limits: isoplane_contracts::config::Limits,
        debug_occupancy_ms: Option<u32>,
        req: isoplane_contracts::guest::HttpRequest,
    ) -> Option<DispatchRecord> {
        // The terminal value is reserved for instance work by the guest ABI.
        let dispatch_id = self
            .next_dispatch
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .ok()?;
        Some(DispatchRecord {
            dispatch_id,
            kind: DispatchKind::Http(req),
            cancel_future: 0,
            occupancy_budget_ms: debug_occupancy_ms.unwrap_or(limits.occupancy_ms_per_dispatch),
            pending_futures_limit: limits.pending_futures_per_dispatch,
            now_ms: crate::execution_engine::accounting::wall_millis(),
        })
    }
}

#[cfg(test)]
mod tests;
