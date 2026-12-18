#[cfg(any(test, feature = "test-util"))]
pub(super) mod fixtures;

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use isoplane_contracts::{
    dispatch::{Accepted, Cancellation, Invocation, MatchDeadline, Refusal},
    guest::invocation::{DispatchKind, DispatchRecord},
    identity::{LocalTarget, Revision},
};
use isoplane_sandbox::wasm_sandbox::RemainingBudget;
use parking_lot::RwLock;
use tokio::sync::oneshot;
use tracing::{instrument::WithSubscriber, Instrument};

use super::{
    accounting::{self, statistics::ExecutionMetrics},
    completion::{InvocationCompletion, InvocationOwner, Receipt, Responder},
    lifecycle::{DeploymentLifecycle, Registration},
    route_breaker::{RouteBreaker, RouteKeyId},
    scheduling::{self, SliceScheduler},
    state::{self, HttpExchange, UnstartedInvocation},
    ExecutionConfig,
};

#[cfg(test)]
use isoplane_contracts::{dispatch::InvocationDispatcher, identity::InvocationTarget};

/// Consume dispatch rights and transfer exactly one unstarted owner into
/// the scheduler. An admission can neither operate a store nor choose a victim.
pub(super) struct InvocationAdmission {
    lifecycle: Arc<DeploymentLifecycle>,
    scheduler: Arc<SliceScheduler>,
    breaker: Arc<RouteBreaker>,
    metrics: Arc<ExecutionMetrics>,
    reports: accounting::ExecutionReports,
    tasks: state::tasks::TaskScope,
    clock: Arc<RwLock<accounting::CompletionClock>>,
    wall_cap: u32,
    response_bytes: usize,
    next_dispatch: AtomicU64,
}

impl InvocationAdmission {
    pub(super) fn new(
        cfg: &ExecutionConfig,
        lifecycle: Arc<DeploymentLifecycle>,
        scheduler: Arc<SliceScheduler>,
        metrics: Arc<ExecutionMetrics>,
        tasks: state::tasks::TaskScope,
        clock: Arc<RwLock<accounting::CompletionClock>>,
        reports: accounting::ExecutionReports,
    ) -> Self {
        Self {
            lifecycle,
            scheduler,
            metrics,
            reports,
            tasks,
            clock,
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
        entry: Arc<Registration>,
        record: &DispatchRecord,
        receipt: Receipt,
    ) -> anyhow::Result<Arc<InvocationOwner>> {
        let module = entry.revision();
        anyhow::ensure!(
            !entry.tenant().trim().is_empty(),
            "module `{module}` has no tenant identity"
        );
        anyhow::ensure!(
            !module.app.trim().is_empty() && !module.version.trim().is_empty(),
            "module `{module}` has incomplete app/version identity"
        );
        InvocationOwner::new(
            entry,
            record,
            RemainingBudget {
                occupancy_ms: record.occupancy_budget_ms,
                slice_wall_ms_cap: self.wall_cap,
                spent_ns: 0,
            },
            Some(receipt),
            self.clock.read().clone(),
        )
    }

    pub(super) async fn admit(
        &self,
        target: LocalTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        let revision = Revision::new(target.app(), target.version());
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
        let generation = self.lifecycle.resolve(&target)?;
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
        let receipt = Receipt::new(id, target, work.permit, deadline, cancel.clone(), terminal);
        let completion = self
            .completion_for(entry, &record, receipt)
            .map_err(|_| Refusal::Unavailable)?;
        let dispatch_id = record.dispatch_id;
        let transport = isoplane_sandbox::wasm_sandbox::ReplyStream::new(self.response_bytes);
        let possible = upload.possible;
        let upload =
            isoplane_sandbox::wasm_sandbox::UploadReader::new(upload.into_reader(), possible);
        let (responder, reply) =
            Responder::for_http(transport.clone(), dispatch_id, cancel.clone());
        let job = Box::new(UnstartedInvocation::new(
            record,
            completion,
            responder,
            HttpExchange {
                stream: Some(transport.clone()),
                upload: Some(upload),
            },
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
                self.metrics
                    .breaker_rejections
                    .fetch_add(1, Ordering::Relaxed);
                InvocationCompletion::reject_submission(
                    *job,
                    super::completion::AdmissionRejection::Breaker(reason),
                );
                return Err(reason);
            }
        }
        // Validate the granted permit after the route check. The queue
        // rechecks the right and cancellation at its commit point.
        if let Some(reason) = job.owner().pre_entry_refusal() {
            InvocationCompletion::reject_submission(
                *job,
                super::completion::AdmissionRejection::Queue(reason),
            );
            return Err(reason);
        }
        self.scheduler
            .enqueue(scheduling::ScheduledInvocation::waiting(job))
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
            now_ms: crate::execution_engine::now_ms(),
        })
    }
}

#[cfg(test)]
mod tests;
