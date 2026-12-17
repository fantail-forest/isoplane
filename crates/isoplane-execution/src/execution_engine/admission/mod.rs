pub(super) mod request;

use super::*;
use crate::execution_engine::admission::request::{dispatch_job, Responder};
use isoplane_contracts::dispatch::{Accepted, Cancellation, Invocation, MatchDeadline, Refusal};
use isoplane_contracts::identity::{InvocationId, LocalTarget};
#[cfg(test)]
use isoplane_contracts::{dispatch::InvocationDispatcher, identity::InvocationTarget};
use tokio::sync::oneshot;
use tracing::{instrument::WithSubscriber, Instrument};

/// Consume dispatch rights and transfer exactly one unstarted owner into
/// the scheduler. An admission can neither operate a store nor choose a victim.
pub(super) struct InvocationAdmission {
    lifecycle: Arc<DeploymentLifecycle>,
    scheduler: Arc<SliceScheduler>,
    breaker: RouteBreaker,
    metrics: Arc<ExecutionMetrics>,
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
    ) -> Self {
        Self {
            lifecycle,
            scheduler,
            metrics,
            tasks,
            clock,
            breaker: RouteBreaker::new(cfg.breaker),
            wall_cap: cfg.slice_wall_ms_cap,
            response_bytes: cfg.response_queue_bytes,
            next_dispatch: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub(super) fn breaker(&self) -> &RouteBreaker {
        &self.breaker
    }

    pub(super) fn completion_for(
        &self,
        entry: Arc<Registration>,
        record: &DispatchRecord,
        invocation: InvocationId,
    ) -> anyhow::Result<Arc<InvocationCompletion>> {
        let module = entry.lease.image.module();
        anyhow::ensure!(
            !entry.lease.owner.trim().is_empty(),
            "module `{module}` has no tenant identity"
        );
        anyhow::ensure!(
            !module.app.trim().is_empty() && !module.version.trim().is_empty(),
            "module `{module}` has incomplete app/version identity"
        );
        InvocationCompletion::new(
            entry,
            record,
            SliceBudget {
                occupancy_ms: record.occupancy_budget_ms,
                slice_wall_ms_cap: self.wall_cap,
                spent_ns: 0,
            },
            Some(invocation),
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
        let completion = self
            .completion_for(entry, &record, work.id)
            .map_err(|_| Refusal::Unavailable)?;
        let (terminal, result) = oneshot::channel();
        let id = work.id;
        completion.observe(id, cancel.clone(), deadline, terminal, target);
        let dispatch_id = record.dispatch_id;
        let transport =
            isoplane_sandbox::wasm_sandbox::streams::ReplyStream::new(self.response_bytes);
        let possible = upload.possible;
        let upload = isoplane_sandbox::wasm_sandbox::streams::UploadReader::new(
            upload.into_reader(),
            possible,
        );
        let (answer, receiver) = oneshot::channel();
        let job = dispatch_job(
            RequestRoute::Handler { route },
            record,
            Some(HttpExchange {
                dispatch_permit: work.permit,
                response: transport.clone(),
                upload: Some(upload),
            }),
            Responder::Async(Arc::new(Mutex::new(Some(answer)))),
            completion,
        );
        self.enqueue(job)?;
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

    pub(super) fn enqueue(&self, job: Box<UnstartedInvocation>) -> Result<(), Refusal> {
        let key = BreakerKey {
            module: job.revision().clone(),
            route: job.route.clone(),
        };
        match self.breaker.check(&key, crate::execution_engine::now_ms()) {
            Ok(ticket) => job.completion.protect(ticket),
            Err(reason) => {
                job.completion
                    .reject(super::completion::AdmissionRejection::Breaker(reason));
                self.metrics
                    .breaker_rejections
                    .fetch_add(1, Ordering::Relaxed);
                answer(
                    &job.responder,
                    InvocationReply::breaker_rejected(job.rec.dispatch_id, reason),
                );
                return Err(match reason {
                    crate::execution_engine::route_breaker::BreakerRejection::Open => {
                        Refusal::BreakerOpen
                    }
                    crate::execution_engine::route_breaker::BreakerRejection::Capacity => {
                        Refusal::BreakerCapacity
                    }
                });
            }
        }
        self.scheduler.enqueue(job)
    }
}

#[cfg(test)]
mod tests;
