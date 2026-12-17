use super::*;

#[derive(Debug, Clone)]
pub enum Target {
    /// Any instance of the module.
    Handler { route: String },
}

enum DispatchResources {
    Http(super::HttpDispatch),
}

impl Target {
    pub(super) fn route(&self) -> String {
        match self {
            Target::Handler { route } => route.clone(),
        }
    }
}

#[derive(Debug)]
pub struct DispatchResult {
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
    pub occupancy_ns: u64,
    /// Telemetry only.
    pub wall_ns: u64,
    pub trap: Option<String>,
    pub instance: InstanceId,
    /// How the dispatch got its instance; see `AcquireSource::label`.
    pub acquired: &'static str,
    /// One for a dispatch that never parked, more if it awaited.
    pub slices: u32,
}

impl DispatchResult {
    pub(super) fn shed(dispatch_id: u64) -> Self {
        Self {
            dispatch_id,
            status: 503,
            headers: vec![("retry-after".into(), "1".into())],
            body: bytes::Bytes::from_static(b"cell shed load"),
            completion: Completion::Trapped,
            occupancy_ns: 0,
            wall_ns: 0,
            trap: Some("shed".into()),
            instance: InstanceId(0),
            acquired: "none",
            slices: 0,
        }
    }
    fn breaker_rejected(dispatch_id: u64, reason: crate::breaker::BreakerRejection) -> Self {
        let reason = match reason {
            crate::breaker::BreakerRejection::Open => "breaker_open",
            crate::breaker::BreakerRejection::Capacity => "breaker_capacity",
        };
        Self {
            dispatch_id,
            status: 503,
            headers: vec![],
            body: bytes::Bytes::from_static(reason.as_bytes()),
            completion: Completion::Trapped,
            occupancy_ns: 0,
            wall_ns: 0,
            trap: Some(reason.into()),
            instance: InstanceId(0),
            acquired: "none",
            slices: 0,
        }
    }
}

/// Whether a call ends its instance. Decided while the guard is still held,
/// because it chooses between releasing the guard and destroying it, and a
/// guard released before the instance is discarded lets another thread enter
/// memory a trap abandoned. A latched trap counts: `settle` promotes it to
/// `Completion::Trapped`.
pub(super) fn ends_the_instance(out: &DispatchOutcome, slot: &Arc<Slot>) -> bool {
    matches!(out.completion, Completion::Trapped | Completion::BudgetKill)
        || (matches!(
            out.completion,
            Completion::Done | Completion::Cancelled | Completion::Failed | Completion::Parked
        ) && slot.ctx.has_trap())
}

#[derive(Clone)]
pub(super) enum Responder {
    #[cfg(any(test, feature = "test-util"))]
    Blocking(std::sync::mpsc::SyncSender<DispatchResult>),
    Async(Arc<Mutex<Option<tokio::sync::oneshot::Sender<DispatchResult>>>>),
}

#[cfg(any(test, feature = "test-util"))]
impl From<std::sync::mpsc::SyncSender<DispatchResult>> for Responder {
    fn from(sender: std::sync::mpsc::SyncSender<DispatchResult>) -> Self {
        Self::Blocking(sender)
    }
}

/// Sends a result to a caller that may have stopped waiting, which is not an
/// error in the cell.
pub(super) fn answer(tx: &Responder, result: DispatchResult) {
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

impl Cell {
    /// Blocks until the response is final: a dispatch that parks and is later
    /// woken keeps this call outstanding.
    #[cfg(any(test, feature = "test-util"))]
    pub fn dispatch_blocking(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        timeout: Duration,
    ) -> crate::Result<DispatchResult> {
        self.dispatch_with_stream(module, target, rec, timeout, None)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dispatch_with_stream(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        timeout: Duration,
        stream: Option<Arc<crate::response_transport::ResponseTransport>>,
    ) -> crate::Result<DispatchResult> {
        self.dispatch_with_http(
            module,
            target,
            rec,
            timeout,
            stream.map(|response| super::HttpDispatch {
                dispatch_permit: Box::new(()),
                response,
                upload: None,
            }),
        )
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dispatch_with_http(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        timeout: Duration,
        http: Option<super::HttpDispatch>,
    ) -> crate::Result<DispatchResult> {
        self.dispatch_with_resources(
            module,
            target,
            rec,
            timeout,
            http.map(DispatchResources::Http),
        )
    }

    pub(crate) async fn dispatch_http_async(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        http: Option<super::HttpDispatch>,
    ) -> crate::Result<DispatchResult> {
        self.dispatch_resources_async(module, target, rec, http.map(DispatchResources::Http))
            .await
    }

    #[cfg(any(test, feature = "test-util"))]
    fn dispatch_with_resources(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        timeout: Duration,
        resources: Option<DispatchResources>,
    ) -> crate::Result<DispatchResult> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.enqueue_dispatch(module, target, rec, resources, tx.into())?;
        rx.recv_timeout(timeout)
            .map_err(|_| anyhow::anyhow!("dispatch did not complete within {timeout:?}"))
    }

    fn enqueue_dispatch(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        resources: Option<DispatchResources>,
        responder: Responder,
    ) -> crate::Result<()> {
        let http = resources.map(|DispatchResources::Http(http)| http);
        let completion = self.completion_owner(module, &rec)?;
        let (stream, upload) = match http {
            Some(http) => {
                completion.hold_dispatch_permit(http.dispatch_permit);
                (Some(http.response), http.upload)
            }
            None => (None, None),
        };
        let route = target.route();
        let now = crate::now_ms();
        let key = BreakerKey {
            module: module.clone(),
            route: route.clone(),
        };
        let dispatch_id = rec.dispatch_id;
        match self.breaker.check(&key, now) {
            Ok(probe) => completion.hold_breaker_probe(probe),
            Err(reason) => {
                completion.reject(super::completion::AdmissionRejection::Breaker(reason));
                self.metrics
                    .breaker_rejections
                    .fetch_add(1, Ordering::Relaxed);
                answer(
                    &responder,
                    DispatchResult::breaker_rejected(dispatch_id, reason),
                );
                return Ok(());
            }
        }
        let job = Box::new(DispatchJob {
            module: module.clone(),
            target: target.into(),
            rec,
            responder,
            stream,
            upload,
            completion,
        });
        self.queue_dispatch(job);
        Ok(())
    }

    pub(super) fn queue_dispatch(&self, job: Box<DispatchJob>) {
        if let Err(job) = self.queue.push_dispatch(job) {
            job.completion
                .reject(super::completion::AdmissionRejection::QueueUnavailable);
            #[cfg(any(test, feature = "test-util"))]
            self.metrics.shed.fetch_add(1, Ordering::Relaxed);
            answer(&job.responder, DispatchResult::shed(job.rec.dispatch_id));
        }
    }

    async fn dispatch_resources_async(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        resources: Option<DispatchResources>,
    ) -> crate::Result<DispatchResult> {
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

    /// Submits without waiting. A dispatch the cell sheds or the breaker
    /// refuses is answered on the returned channel.
    #[cfg(any(test, feature = "test-util"))]
    pub fn submit(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
    ) -> crate::Result<std::sync::mpsc::Receiver<DispatchResult>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.submit_with(module, target, rec, tx)?;
        Ok(rx)
    }

    /// Submits onto a caller-provided channel that many submissions may
    /// share; results carry [`DispatchResult::dispatch_id`] for matching.
    /// A shed or breaker refusal is sent from the calling thread and every
    /// other result from an execution-pool thread, so a channel the caller
    /// lets fill stops the caller or the cell.
    #[cfg(any(test, feature = "test-util"))]
    pub fn submit_with(
        &self,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        responder: std::sync::mpsc::SyncSender<DispatchResult>,
    ) -> crate::Result<()> {
        self.enqueue_dispatch(module, target, rec, None, responder.into())
    }

    /// Async form, for callers already on a reactor.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn dispatch(
        self: &Arc<Self>,
        module: &Revision,
        target: Target,
        rec: DispatchRecord,
        timeout: Duration,
    ) -> crate::Result<DispatchResult> {
        tokio::time::timeout(
            timeout,
            self.dispatch_resources_async(module, target, rec, None),
        )
        .await
        .map_err(|_| anyhow::anyhow!("dispatch did not complete within {timeout:?}"))?
    }

    /// Delivers a host future's result through the cell runtime.
    #[cfg(any(test, feature = "test-util"))]
    pub fn complete_future(
        &self,
        id: u64,
        result: isoplane_contracts::guest::result::ResultRecord,
    ) {
        self.rt.settle_future(id, result);
    }

    pub(crate) fn occupancy_budget_ms(&self, module: &Revision) -> u32 {
        self.modules.read().get(module).map_or(
            isoplane_contracts::config::Limits::default().occupancy_ms_per_dispatch,
            |m| {
                m.debug_occupancy_ms
                    .unwrap_or(m.manifest.effective_limits().occupancy_ms_per_dispatch)
            },
        )
    }

    pub(crate) fn pending_futures_limit(&self, module: &Revision) -> u32 {
        self.modules.read().get(module).map_or(
            isoplane_contracts::config::Limits::default().pending_futures_per_dispatch,
            |m| m.manifest.effective_limits().pending_futures_per_dispatch,
        )
    }

    pub fn http_record(
        &self,
        module: &Revision,
        req: isoplane_contracts::guest::HttpRequest,
    ) -> DispatchRecord {
        let occupancy_budget_ms = self.occupancy_budget_ms(module);
        DispatchRecord {
            dispatch_id: self.next_dispatch.fetch_add(1, Ordering::Relaxed),
            kind: DispatchKind::Http(req),
            cancel_future: 0,
            occupancy_budget_ms,
            pending_futures_limit: self.pending_futures_limit(module),
            now_ms: crate::now_ms(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::pool::cell_tests::{app, cell, http};
    use crate::fakes::{FakeBehaviour, Step};
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[tokio::test(start_paused = true)]
    async fn http_waits_through_long_parks_and_arms_idle_cleanup_on_completion() {
        let cell = cell(CellConfig {
            exec_threads: 0,
            ..crate::fakes::cell_config("long-http")
        });
        let module = app(
            &cell,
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
        let request = cell.dispatch_http_async(
            &module,
            Target::Handler { route: "/".into() },
            http(1),
            None,
        );
        let mut request = std::pin::pin!(request);
        let mut context = Context::from_waker(Waker::noop());
        assert!(request.as_mut().poll(&mut context).is_pending());
        let Job::Dispatch(job) = cell.queue.pop(0).expect("queued request") else {
            panic!("expected request");
        };
        cell.run_dispatch(*job);
        cell.queue.job_done(0);
        let slot = cell.slot(cell.resident_ids()[0]).expect("parked instance");
        assert_eq!(slot.ctx.background.idle_stop_at(), None);
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(request.as_mut().poll(&mut context).is_pending());
        let future = cell
            .rt
            .futures
            .pending_of_dispatch(slot.id, 1, "clock_deadline_in")[0];
        cell.complete_future(
            future,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        let Job::Wake(wake) = cell.queue.pop(0).expect("queued completion") else {
            panic!("expected wake");
        };
        cell.run_reserved_wake(wake);
        cell.queue.job_done(0);
        let Poll::Ready(result) = request.as_mut().poll(&mut context) else {
            panic!("completed request must answer");
        };
        assert_eq!(result.expect("response").status, 200);
        assert!(slot.ctx.background.idle_stop_at().is_some());
        cell.shutdown();
    }
}
