pub(super) mod request;

use super::*;
use crate::execution_engine::admission::request::{dispatch_job, Responder};
use isoplane_contracts::dispatch::{
    Accepted, Cancellation, Invocation, InvocationDispatcher, MatchDeadline, Refusal,
};
use isoplane_contracts::identity::InvocationTarget;
use tokio::sync::oneshot;
use tracing::{instrument::WithSubscriber, Instrument};

pub(super) struct InvocationAdmission<'a> {
    engine: &'a ExecutionEngine,
}

impl<'a> InvocationAdmission<'a> {
    pub(super) fn new(engine: &'a ExecutionEngine) -> Self {
        Self { engine }
    }

    fn admit(
        &self,
        target: InvocationTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        let engine = self.engine;
        // Reserve before checking intake, so cleanup cannot miss a reply
        // handoff between queue admission and registering the response task.
        let delivery = engine.cleanup.token();
        if engine.shutdown.load(Ordering::Acquire) {
            return Err(Refusal::Unavailable);
        }
        let generation = engine.lifecycle.resolve(&target)?;
        if cancel.is_cancelled() {
            return Err(Refusal::Cancelled);
        }
        if deadline.expired() {
            return Err(Refusal::Expired);
        }
        let entry = generation.ok_or(Refusal::StaleTarget)?;
        let isoplane_contracts::dispatch::Payload::Http { head, upload } = work.payload;
        let route = head.path.clone();
        let record = engine
            .http_for(&entry, head.into())
            .ok_or(Refusal::Unavailable)?;
        let completion = engine
            .completion_for(entry, &record, work.id)
            .map_err(|_| Refusal::Unavailable)?;
        let (terminal, result) = oneshot::channel();
        let id = work.id;
        completion.observe(id, cancel.clone(), deadline, terminal, target.retain());
        let dispatch_id = record.dispatch_id;
        let transport = isoplane_sandbox::wasm_sandbox::streams::ReplyStream::new(
            engine.cfg.response_queue_bytes,
        );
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
        engine.reactor().spawn(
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
        match self
            .engine
            .breaker
            .check(&key, crate::execution_engine::now_ms())
        {
            Ok(ticket) => job.completion.protect(ticket),
            Err(reason) => {
                job.completion
                    .reject(super::completion::AdmissionRejection::Breaker(reason));
                self.engine
                    .metrics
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
        self.engine.scheduler.enqueue(job)
    }
}

#[async_trait::async_trait]
impl InvocationDispatcher for ExecutionEngine {
    async fn dispatch(
        &self,
        target: InvocationTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        let revision = Revision::new(target.app(), target.version());
        let registration = target.registration();
        let invocation = work.id;
        let accepted = InvocationAdmission::new(self).admit(target, work, deadline, cancel);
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
}

#[cfg(test)]
mod tests;
