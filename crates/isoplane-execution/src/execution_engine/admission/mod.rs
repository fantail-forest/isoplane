pub(super) mod request;

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use isoplane_contracts::{
    dispatch::{Accepted, Cancellation, Invocation, MatchDeadline, Refusal},
    guest::invocation::DispatchRecord,
    identity::{LocalTarget, Revision},
};
use isoplane_sandbox::wasm_sandbox::RemainingBudget;
use parking_lot::{Mutex, RwLock};
use tokio::sync::oneshot;
use tracing::{instrument::WithSubscriber, Instrument};

use self::request::{dispatch_job, Responder};
use super::{
    accounting::{self, statistics::ExecutionMetrics},
    completion::{InvocationCompletion, InvocationOwner, Receipt},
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
        let (answer, receiver) = oneshot::channel();
        let job = dispatch_job(
            record,
            Some(HttpExchange {
                response: transport.clone(),
                upload: Some(upload),
            }),
            Responder::Async(Arc::new(Mutex::new(Some(answer)))),
            completion,
        );
        self.enqueue(route, job)?;
        let output = transport.clone();
        let guard = cancel.clone().drop_guard();
        self.tasks.reactor().spawn(
            async move {
                let _delivery = delivery;
                let mut receiver = receiver;
                let response = tokio::select! {
                    result=&mut receiver=>result,
                    ()=cancel.cancelled()=>{output.cancel();receiver.await},
                };
                crate::execution_engine::completion::reply::deliver(&output, dispatch_id, response);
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
            Ok(ticket) => job.completion.protect(ticket),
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
        if let Some(reason) = job.completion.pre_entry_refusal() {
            InvocationCompletion::reject_submission(
                *job,
                super::completion::AdmissionRejection::Queue(reason),
            );
            return Err(reason);
        }
        self.scheduler
            .enqueue(scheduling::ScheduledInvocation::waiting(job))
    }
}

#[cfg(test)]
mod tests;
