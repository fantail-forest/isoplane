//! In-process submission helpers for scripted execution tests.
use isoplane_contracts::{guest::invocation::DispatchRecord, identity::Revision};
use std::{sync::Arc, time::Duration};

use crate::execution_engine::{
    completion::{InvocationReply, Responder},
    state::UnstartedInvocation,
    ExecutionEngine,
};
#[cfg(test)]
use crate::execution_engine::{scheduling::Visit, ExecutionConfig};

#[derive(Default)]
pub(in crate::execution_engine) struct ScriptedExchange {
    pub(in crate::execution_engine) stream:
        Option<Arc<isoplane_sandbox::wasm_sandbox::ReplyStream>>,
    pub(in crate::execution_engine) upload:
        Option<Arc<isoplane_sandbox::wasm_sandbox::UploadReader>>,
}

impl UnstartedInvocation {
    pub(in crate::execution_engine) fn fixture(
        record: DispatchRecord,
        owner: Arc<super::InvocationOwner>,
        responder: Responder,
        exchange: ScriptedExchange,
    ) -> Self {
        let invocation = owner
            .placement()
            .expect("scripted invocation has a receipt")
            .invocation;
        let upload = match &record.kind {
            super::DispatchKind::Http(_) => Some(
                exchange
                    .upload
                    .unwrap_or_else(|| super::UploadReader::new(None, false)),
            ),
            super::DispatchKind::Background => None,
        };
        let scope =
            super::DispatchScope::request(record.dispatch_id, invocation, upload, exchange.stream);
        Self::new(record, owner, responder, scope)
    }
}

#[derive(Debug, Clone)]
pub enum RequestRoute {
    /// Any instance of the module.
    Handler { route: String },
}

impl ExecutionEngine {
    /// Blocks until the response is final: a dispatch that parks and is later
    /// woken keeps this call outstanding.
    pub fn dispatch_blocking(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
    ) -> anyhow::Result<InvocationReply> {
        self.dispatch_with_stream(module, target, rec, timeout, None)
    }

    pub(crate) fn dispatch_with_stream(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
        stream: Option<Arc<isoplane_sandbox::wasm_sandbox::ReplyStream>>,
    ) -> anyhow::Result<InvocationReply> {
        let resources = ScriptedExchange {
            stream,
            upload: None,
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.enqueue_dispatch(module, target, rec, resources, tx.into())?;
        rx.recv_timeout(timeout)
            .map_err(|_| anyhow::anyhow!("dispatch did not complete within {timeout:?}"))
    }

    fn enqueue_dispatch(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        resources: ScriptedExchange,
        responder: Responder,
    ) -> anyhow::Result<()> {
        let owner = self.completion_owner(module, &rec)?;
        let RequestRoute::Handler { route } = target;
        let job = Box::new(UnstartedInvocation::fixture(
            rec, owner, responder, resources,
        ));
        // The synchronous test submission observes refusal on its responder.
        if let Err(reason) = self.admission.enqueue(route, job) {
            tracing::debug!(?reason, "submission refused");
        }
        Ok(())
    }

    async fn dispatch_resources_async(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
    ) -> anyhow::Result<InvocationReply> {
        let (tx, rx) = Responder::channel();
        self.enqueue_dispatch(module, target, rec, ScriptedExchange::default(), tx)?;
        rx.await
            .map_err(|_| anyhow::anyhow!("dispatch response channel closed before completion"))
    }

    /// Submits without waiting. A dispatch the executor sheds or the breaker
    /// refuses is answered on the returned channel.
    pub fn submit(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
    ) -> anyhow::Result<std::sync::mpsc::Receiver<InvocationReply>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.submit_with(module, target, rec, tx)?;
        Ok(rx)
    }

    /// Submits onto a caller-provided channel that many submissions may
    /// share; results carry [`InvocationReply::dispatch_id`] for matching.
    /// A shed or breaker refusal is sent from the calling thread and every
    /// other result from an execution-pool thread, so a channel the caller
    /// lets fill stops the caller or the executor.
    pub fn submit_with(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        responder: std::sync::mpsc::SyncSender<InvocationReply>,
    ) -> anyhow::Result<()> {
        self.enqueue_dispatch(
            module,
            target,
            rec,
            ScriptedExchange::default(),
            responder.into(),
        )
    }

    /// Async form, for callers already on a reactor.
    pub async fn dispatch(
        self: &Arc<Self>,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
    ) -> anyhow::Result<InvocationReply> {
        tokio::time::timeout(timeout, self.dispatch_resources_async(module, target, rec))
            .await
            .map_err(|_| anyhow::anyhow!("dispatch did not complete within {timeout:?}"))?
    }

    /// Delivers a host future's result through the executor runtime.
    pub fn complete_future(
        &self,
        id: u64,
        result: isoplane_contracts::guest::result::ResultRecord,
    ) {
        self.scheduler.completion().settle_test_result(id, result);
    }

    pub fn http_record(
        &self,
        module: &Revision,
        req: isoplane_contracts::guest::HttpRequest,
    ) -> DispatchRecord {
        // Some test guests embed the dispatch ID in their Wasm assertions
        // and therefore construct a record before compiling or registering.
        let entry = self.lifecycle.current(module);
        match entry {
            Some(entry) => self.admission.http_for(&entry, req),
            None => self
                .admission
                .http_with_limits(Default::default(), None, req),
        }
        .expect("test dispatch id is available")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
    use crate::fakes::{FakeBehaviour, Step};
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[tokio::test(start_paused = true)]
    async fn http_waits_through_long_parks_and_arms_idle_cleanup_on_completion() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("long-http")
        });
        let module = app(
            &executor,
            "long-http",
            FakeBehaviour::program([
                Step::Park {
                    imports: vec![("clock_deadline_in", 600_000)],
                },
                Step::Done {
                    status: 200,
                    body: vec![],
                },
            ]),
        );
        let request = executor.dispatch_resources_async(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
        );
        let mut request = std::pin::pin!(request);
        let mut context = Context::from_waker(Waker::noop());
        assert!(request.as_mut().poll(&mut context).is_pending());
        let Visit::Dispatch(job) = executor.scheduler.ready().pop(0).expect("queued request")
        else {
            panic!("expected request");
        };
        executor.scheduler.run_dispatch(*job);
        executor.scheduler.ready().job_done(0);
        let slot = executor
            .slot(executor.resident_ids()[0])
            .expect("parked instance");
        assert_eq!(slot.idle_stop_at(), None);
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(request.as_mut().poll(&mut context).is_pending());
        let future = executor
            .futures()
            .pending_of_dispatch(slot.id(), 1, "clock_deadline_in")[0];
        executor.complete_future(
            future,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        let Visit::Wake(wake) = executor
            .scheduler
            .ready()
            .pop(0)
            .expect("queued completion")
        else {
            panic!("expected wake");
        };
        executor.scheduler.run_reserved_wake(wake, &mut None);
        executor.scheduler.ready().job_done(0);
        let Poll::Ready(result) = request.as_mut().poll(&mut context) else {
            panic!("completed request must answer");
        };
        assert_eq!(result.expect("response").status, 200);
        assert!(slot.idle_stop_at().is_some());
        executor.shutdown_blocking();
    }
}
