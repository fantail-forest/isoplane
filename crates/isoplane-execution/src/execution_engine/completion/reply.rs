//! The per-invocation answer and its handoff to the HTTP stream.
use isoplane_contracts::dispatch::Cancellation;
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{Completion, ReplyStream};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::oneshot;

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
    pub(super) fn retry_headers() -> Vec<(String, String)> {
        vec![(
            "retry-after".into(),
            isoplane_contracts::dispatch::OVERLOAD_RETRY_SECONDS.into(),
        )]
    }

    pub(super) fn shed(dispatch_id: u64) -> Self {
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
    pub(super) fn breaker_rejected(dispatch_id: u64, reason: &'static str) -> Self {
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

/// The right to end a successful stream travels with the answer. Sending
/// its final frame independently can let the client start a new request
/// while the previous invocation still owns an exclusive debug turn.
pub(super) struct ReplyHandoff {
    sender: Responder,
    response: InvocationReply,
    stream: Option<Arc<ReplyStream>>,
}

impl ReplyHandoff {
    pub(super) fn new(
        sender: Responder,
        response: InvocationReply,
        stream: Option<Arc<ReplyStream>>,
    ) -> Self {
        Self {
            sender,
            response,
            stream,
        }
    }

    pub(super) fn completion(&self) -> Completion {
        self.response.completion
    }

    pub(super) fn send(self) {
        if let Some(stream) = self.stream {
            stream.finish();
        }
        self.sender.send(self.response);
    }
}

enum Sender {
    Async(oneshot::Sender<InvocationReply>),
    #[cfg(any(test, feature = "test-util"))]
    Blocking(std::sync::mpsc::SyncSender<InvocationReply>),
}

/// The same single answer remains reachable during worker unwinding.
/// Dropping the receiving client is an ordinary completion.
#[derive(Clone)]
pub(in crate::execution_engine) struct Responder(Arc<Mutex<Option<Sender>>>);

#[cfg(any(test, feature = "test-util"))]
impl From<std::sync::mpsc::SyncSender<InvocationReply>> for Responder {
    fn from(sender: std::sync::mpsc::SyncSender<InvocationReply>) -> Self {
        Self(Arc::new(Mutex::new(Some(Sender::Blocking(sender)))))
    }
}

impl Responder {
    pub(in crate::execution_engine) fn channel() -> (Self, oneshot::Receiver<InvocationReply>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(Sender::Async(tx))))), rx)
    }

    /// Prepare both ends before enqueue. The host starts delivery only
    /// after acceptance, independently of the caller polling for headers.
    pub(in crate::execution_engine) fn for_http(
        stream: Arc<ReplyStream>,
        dispatch_id: u64,
        cancel: Cancellation,
    ) -> (Self, impl std::future::Future<Output = ()> + Send + 'static) {
        let (responder, mut answer) = Self::channel();
        (responder, async move {
            let result = tokio::select! {
                result = &mut answer => result,
                () = cancel.cancelled() => {
                    stream.cancel();
                    answer.await
                }
            };
            deliver(&stream, dispatch_id, result);
        })
    }

    pub(in crate::execution_engine) fn reject(
        self,
        owner: Arc<super::InvocationOwner>,
        rejection: super::AdmissionRejection,
    ) {
        let id = owner.dispatch_id();
        let reply = match &rejection {
            super::AdmissionRejection::Breaker(_) => {
                InvocationReply::breaker_rejected(id, rejection.code())
            }
            super::AdmissionRejection::Queue(_) => InvocationReply::shed(id),
        };
        owner.reject(rejection);
        self.send(reply);
    }

    pub(super) fn send(&self, result: InvocationReply) {
        let dispatch_id = result.dispatch_id;
        let sender = self.0.lock().take();
        let disconnected = match sender {
            Some(Sender::Async(tx)) => tx.send(result).is_err(),
            #[cfg(any(test, feature = "test-util"))]
            Some(Sender::Blocking(tx)) => tx.send(result).is_err(),
            None => return,
        };
        if disconnected {
            tracing::debug!(
                dispatch_id,
                "the caller stopped waiting before its dispatch was answered"
            );
        }
    }
}

fn deliver(
    stream: &ReplyStream,
    dispatch_id: u64,
    result: Result<InvocationReply, tokio::sync::oneshot::error::RecvError>,
) {
    match result {
        Ok(mut result) => {
            // Only a completed guest dispatch owns its response body. A guest may
            // intentionally return any HTTP status, including a 5xx.
            if result.completion != isoplane_sandbox::wasm_sandbox::Completion::Done {
                // The invocation owner publishes the classified failure.
                // Transport diagnostics cannot include guest abort text.
                result.body = bytes::Bytes::new();
                result
                    .headers
                    .retain(|(name, _)| name.eq_ignore_ascii_case("retry-after"));
            }
            if stream.has_started() {
                // A successful stream ends at the owner's handoff.
                if let Some(error) = result.trap {
                    stream.fail(error);
                }
            } else {
                if let Err(error) =
                    stream.start_buffered(result.status, result.headers, result.body)
                {
                    stream.fail(format!("buffered response: {error:?}"));
                }
            }
        }
        Err(error) => stream.fail(format!("dispatch failed: {error}")),
    }
    if !stream.has_owner() {
        stream.acknowledge_settlement();
    }
    stream.record_buffers(dispatch_id);
}
