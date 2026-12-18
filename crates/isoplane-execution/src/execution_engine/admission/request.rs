use std::sync::{atomic::Ordering, Arc};

use isoplane_contracts::guest::invocation::{DispatchKind, DispatchRecord};
use isoplane_sandbox::wasm_sandbox::Completion;
use parking_lot::Mutex;

use crate::execution_engine::{
    completion::InvocationOwner,
    lifecycle::Registration,
    state::{HttpExchange, UnstartedInvocation},
};

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::{InstanceId, Revision};
#[cfg(any(test, feature = "test-util"))]
use std::time::Duration;

#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::ExecutionEngine;

#[cfg(test)]
use crate::execution_engine::{scheduling::Visit, ExecutionConfig};

#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Clone)]
pub enum RequestRoute {
    /// Any instance of the module.
    Handler { route: String },
}

#[derive(Debug)]
pub struct InvocationReply {
    /// Echoed so a caller draining one channel for many dispatches can match
    /// a result to its dispatch; completions arrive out of order.
    pub dispatch_id: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Buffered response bytes remain charged while any requester holds them.
    pub body: bytes::Bytes,
    pub completion: Completion,
    /// Occupancy measured when this response is assembled.
    /// The final dispatch completion event also includes remaining reactor work.
    #[cfg(any(test, feature = "test-util"))]
    pub occupancy_ns: u64,
    /// Telemetry only.
    #[cfg(any(test, feature = "test-util"))]
    pub wall_ns: u64,
    pub trap: Option<String>,
    #[cfg(any(test, feature = "test-util"))]
    pub instance: InstanceId,
    /// How the dispatch got its instance; see `Allocation::label`.
    #[cfg(any(test, feature = "test-util"))]
    pub acquired: &'static str,
    /// One for a dispatch that never parked, more if it awaited.
    #[cfg(any(test, feature = "test-util"))]
    pub slices: u32,
}

impl InvocationReply {
    pub(in crate::execution_engine) fn retry_headers() -> Vec<(String, String)> {
        vec![(
            "retry-after".into(),
            isoplane_contracts::dispatch::OVERLOAD_RETRY_SECONDS.into(),
        )]
    }

    pub(in crate::execution_engine) fn shed(dispatch_id: u64) -> Self {
        Self {
            dispatch_id,
            status: 503,
            headers: Self::retry_headers(),
            body: bytes::Bytes::from_static(b"cell shed load"),
            completion: Completion::Trapped,
            #[cfg(any(test, feature = "test-util"))]
            occupancy_ns: 0,
            #[cfg(any(test, feature = "test-util"))]
            wall_ns: 0,
            trap: Some("shed".into()),
            #[cfg(any(test, feature = "test-util"))]
            instance: InstanceId(0),
            #[cfg(any(test, feature = "test-util"))]
            acquired: "none",
            #[cfg(any(test, feature = "test-util"))]
            slices: 0,
        }
    }
    pub(in crate::execution_engine) fn breaker_rejected(
        dispatch_id: u64,
        reason: &'static str,
    ) -> Self {
        Self {
            dispatch_id,
            status: 503,
            headers: vec![],
            body: bytes::Bytes::from_static(reason.as_bytes()),
            completion: Completion::Trapped,
            #[cfg(any(test, feature = "test-util"))]
            occupancy_ns: 0,
            #[cfg(any(test, feature = "test-util"))]
            wall_ns: 0,
            trap: Some(reason.into()),
            #[cfg(any(test, feature = "test-util"))]
            instance: InstanceId(0),
            #[cfg(any(test, feature = "test-util"))]
            acquired: "none",
            #[cfg(any(test, feature = "test-util"))]
            slices: 0,
        }
    }
}

#[derive(Clone)]
pub(in crate::execution_engine) enum Responder {
    #[cfg(any(test, feature = "test-util"))]
    Blocking(std::sync::mpsc::SyncSender<InvocationReply>),
    Async(Arc<Mutex<Option<tokio::sync::oneshot::Sender<InvocationReply>>>>),
}

#[cfg(any(test, feature = "test-util"))]
impl From<std::sync::mpsc::SyncSender<InvocationReply>> for Responder {
    fn from(sender: std::sync::mpsc::SyncSender<InvocationReply>) -> Self {
        Self::Blocking(sender)
    }
}

/// Sends a result to a caller that may have stopped waiting, which is not an
/// error in the executor.
pub(in crate::execution_engine) fn answer(tx: &Responder, result: InvocationReply) {
    let dispatch_id = result.dispatch_id;
    let disconnected = match tx {
        #[cfg(any(test, feature = "test-util"))]
        Responder::Blocking(tx) => tx.send(result).is_err(),
        Responder::Async(tx) => match tx.lock().take() {
            Some(tx) => tx.send(result).is_err(),
            None => return,
        },
    };
    if disconnected {
        tracing::debug!(
            dispatch_id,
            "the caller stopped waiting before its dispatch was answered"
        );
    }
}

pub(super) fn dispatch_job(
    rec: DispatchRecord,
    resources: Option<HttpExchange>,
    responder: Responder,
    completion: Arc<InvocationOwner>,
) -> Box<UnstartedInvocation> {
    let (stream, upload) = match resources {
        Some(http) => (Some(http.response), http.upload),
        None => (None, None),
    };
    Box::new(UnstartedInvocation {
        provisional: None,
        rec,
        responder,
        stream,
        upload,
        completion,
    })
}

#[cfg(any(test, feature = "test-util"))]
impl ExecutionEngine {
    /// Blocks until the response is final: a dispatch that parks and is later
    /// woken keeps this call outstanding.
    #[cfg(any(test, feature = "test-util"))]
    pub fn dispatch_blocking(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
    ) -> anyhow::Result<InvocationReply> {
        self.dispatch_with_stream(module, target, rec, timeout, None)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dispatch_with_stream(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
        stream: Option<Arc<isoplane_sandbox::wasm_sandbox::ReplyStream>>,
    ) -> anyhow::Result<InvocationReply> {
        self.dispatch_with_http(
            module,
            target,
            rec,
            timeout,
            stream.map(|response| HttpExchange {
                response,
                upload: None,
            }),
        )
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dispatch_with_http(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
        http: Option<HttpExchange>,
    ) -> anyhow::Result<InvocationReply> {
        self.dispatch_with_resources(module, target, rec, timeout, http)
    }

    #[cfg(test)]
    pub(crate) async fn dispatch_http_async(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        http: Option<HttpExchange>,
    ) -> anyhow::Result<InvocationReply> {
        self.dispatch_resources_async(module, target, rec, http)
            .await
    }

    #[cfg(any(test, feature = "test-util"))]
    fn dispatch_with_resources(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
        resources: Option<HttpExchange>,
    ) -> anyhow::Result<InvocationReply> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.enqueue_dispatch(module, target, rec, resources, tx.into())?;
        rx.recv_timeout(timeout)
            .map_err(|_| anyhow::anyhow!("dispatch did not complete within {timeout:?}"))
    }

    #[cfg(any(test, feature = "test-util"))]
    fn enqueue_dispatch(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        resources: Option<HttpExchange>,
        responder: Responder,
    ) -> anyhow::Result<()> {
        let owner = self.completion_owner(module, &rec)?;
        let RequestRoute::Handler { route } = target;
        let job = dispatch_job(rec, resources, responder, owner);
        // The synchronous test submission observes refusal on its responder.
        if let Err(reason) = self.admission.enqueue(route, job) {
            tracing::debug!(?reason, "submission refused");
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-util"))]
    async fn dispatch_resources_async(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        resources: Option<HttpExchange>,
    ) -> anyhow::Result<InvocationReply> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.enqueue_dispatch(
            module,
            target,
            rec,
            resources,
            Responder::Async(Arc::new(Mutex::new(Some(tx)))),
        )?;
        rx.await
            .map_err(|_| anyhow::anyhow!("dispatch response channel closed before completion"))
    }

    /// Submits without waiting. A dispatch the executor sheds or the breaker
    /// refuses is answered on the returned channel.
    #[cfg(any(test, feature = "test-util"))]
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
    #[cfg(any(test, feature = "test-util"))]
    pub fn submit_with(
        &self,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        responder: std::sync::mpsc::SyncSender<InvocationReply>,
    ) -> anyhow::Result<()> {
        self.enqueue_dispatch(module, target, rec, None, responder.into())
    }

    /// Async form, for callers already on a reactor.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn dispatch(
        self: &Arc<Self>,
        module: &Revision,
        target: RequestRoute,
        rec: DispatchRecord,
        timeout: Duration,
    ) -> anyhow::Result<InvocationReply> {
        tokio::time::timeout(
            timeout,
            self.dispatch_resources_async(module, target, rec, None),
        )
        .await
        .map_err(|_| anyhow::anyhow!("dispatch did not complete within {timeout:?}"))?
    }

    /// Delivers a host future's result through the executor runtime.
    #[cfg(any(test, feature = "test-util"))]
    pub fn complete_future(
        &self,
        id: u64,
        result: isoplane_contracts::guest::result::ResultRecord,
    ) {
        self.completion.settle_test_result(id, result);
    }

    #[cfg(any(test, feature = "test-util"))]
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

impl super::InvocationAdmission {
    /// Freeze budget and limits from the same generation that issued the pin.
    pub(super) fn http_for(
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
        let request = executor.dispatch_http_async(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
            None,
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
