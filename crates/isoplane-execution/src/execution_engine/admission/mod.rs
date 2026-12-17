pub(super) mod request;

use super::*;
use crate::execution_engine::admission::request::{dispatch_job, InvocationResources, Responder};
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
        let revision = Revision::new(target.app(), target.version());
        let owner = engine.module_tenant(&revision);
        if owner
            .as_ref()
            .is_some_and(|actual| actual != target.tenant())
        {
            return Err(Refusal::Forbidden);
        }
        if cancel.is_cancelled() {
            return Err(Refusal::Cancelled);
        }
        if deadline.expired() {
            return Err(Refusal::Expired);
        }
        if owner.is_none() {
            return Err(Refusal::StaleTarget);
        }
        let isoplane_contracts::dispatch::Payload::Http { head, upload } = work.payload;
        let route = head.path.clone();
        let record = engine.http_record(&revision, head.into());
        let completion = engine
            .completion_owner(&revision, &record)
            .map_err(|_| Refusal::StaleTarget)?;
        if completion.entry.tenant != target.tenant() {
            return Err(Refusal::Forbidden);
        }
        if completion.entry.registration != target.registration() {
            return Err(Refusal::StaleTarget);
        }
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
            &revision,
            RequestRoute::Handler { route },
            record,
            Some(InvocationResources::Http(HttpExchange {
                dispatch_permit: work.permit,
                response: transport.clone(),
                upload: Some(upload),
            })),
            Responder::Async(Arc::new(Mutex::new(Some(answer)))),
            completion,
        );
        self.enqueue(job)?;
        let output = transport.clone();
        let guard = cancel.clone().drop_guard();
        engine.reactor().spawn(
            async move {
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

    pub(super) fn enqueue(&self, job: Box<AcceptedInvocation>) -> Result<(), Refusal> {
        let key = BreakerKey {
            module: job.module.clone(),
            route: job.target.route(),
        };
        match self
            .engine
            .breaker
            .check(&key, crate::execution_engine::now_ms())
        {
            Ok(probe) => job.completion.hold_breaker_probe(probe),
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
        self.schedule(job)
    }

    pub(super) fn schedule(&self, job: Box<AcceptedInvocation>) -> Result<(), Refusal> {
        let (shed, decision) = match self.engine.scheduler.push_dispatch(job) {
            Ok(None) => return Ok(()),
            Ok(Some(displaced)) => (displaced, Ok(())),
            Err((reason, refused)) => (refused, Err(reason)),
        };
        shed.completion
            .reject(super::completion::AdmissionRejection::QueueUnavailable);
        #[cfg(any(test, feature = "test-util"))]
        self.engine.metrics.shed.fetch_add(1, Ordering::Relaxed);
        answer(&shed.responder, InvocationReply::shed(shed.rec.dispatch_id));
        decision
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
        InvocationAdmission::new(self).admit(target, work, deadline, cancel)
    }
}

impl AcceptedInvocation {
    pub(super) fn finish_unstarted(self, cause: Refusal) {
        let (reason, status) = if cause == Refusal::Cancelled {
            (TerminalReason::RequestCancelled, 499)
        } else {
            (TerminalReason::Expired, 503)
        };
        self.completion.select(reason, status);
        self.completion.finish();
        self.completion.answer(
            &self.responder,
            InvocationReply {
                status,
                headers: Vec::new(),
                body: bytes::Bytes::new(),
                trap: Some(reason.label().into()),
                ..InvocationReply::shed(self.rec.dispatch_id)
            },
        );
    }
}

#[cfg(test)]
mod tests;
