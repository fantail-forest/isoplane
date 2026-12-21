//! The per-invocation answer and its handoff to the HTTP stream.
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::InstanceId;
use isoplane_contracts::{
    dispatch::{Accepted, Cancellation, WorkPermit},
    guest::invocation::GuestDispatch,
    identity::DispatchId,
    streams::{ReplyHead, Upload},
};
use isoplane_sandbox::wasm_sandbox::{
    Completion, DispatchScope, RemainingBudget, ReplyDelivery, ReplyStream,
};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::oneshot;
use tracing::{instrument::WithSubscriber, Instrument};

use super::{CorrelationExhausted, InvocationOwner, Receipt};
use crate::execution_engine::state::{tasks::Handoff, PlacementRequest, UnstartedInvocation};

/// Bind both answer channels and the guest endpoints to one admitted
/// attempt. They are provisional until the scheduler accepts the owner.
pub(in crate::execution_engine) struct RequestCompletion {
    wall_cap: u32,
    response_bytes: usize,
}

impl RequestCompletion {
    pub(in crate::execution_engine) fn new(wall_cap: u32, response_bytes: usize) -> Self {
        Self {
            wall_cap,
            response_bytes,
        }
    }

    pub(in crate::execution_engine) fn owner(
        &self,
        record: &GuestDispatch,
        receipt: Receipt,
    ) -> Result<Arc<InvocationOwner>, CorrelationExhausted> {
        receipt.start(
            record,
            RemainingBudget {
                occupancy_ms: record.occupancy_budget_ms,
                slice_wall_ms_cap: self.wall_cap,
                spent_ns: 0,
            },
        )
    }

    /// Refusal drops the launch right without arming cancellation. Once
    /// accepted, delivery runs even before the caller polls for headers.
    pub(in crate::execution_engine) fn bind<'a>(
        &self,
        deliver: Handoff<'a>,
        placement: PlacementRequest,
        permit: WorkPermit,
        record: GuestDispatch,
        upload: Upload,
        cancel: Cancellation,
    ) -> Result<(Box<UnstartedInvocation>, impl FnOnce() -> Accepted + 'a), CorrelationExhausted>
    {
        let id = placement.invocation();
        let dispatch = record.dispatch_id;
        let (receipt, result) = Receipt::open(placement, permit);
        let owner = self.owner(&record, receipt)?;
        let transport = ReplyStream::new(self.response_bytes);
        let (responder, answer) = Responder::channel();
        let scope = DispatchScope::request(dispatch, id, upload, transport.clone());
        let job = Box::new(UnstartedInvocation::new(record, owner, responder, scope));
        Ok((job, move || {
            let guard = cancel.clone().drop_guard();
            let reply = Self::deliver(transport.clone(), dispatch, cancel, answer);
            deliver.start(
                reply
                    .instrument(tracing::Span::current())
                    .with_current_subscriber(),
            );
            Accepted::new(
                id,
                async move {
                    let reply = transport.exchange().await?;
                    guard.disarm();
                    Ok(reply)
                },
                result,
            )
        }))
    }

    async fn deliver(
        stream: Arc<ReplyStream>,
        dispatch_id: DispatchId,
        cancel: Cancellation,
        mut answer: oneshot::Receiver<InvocationReply>,
    ) {
        let result = tokio::select! {
            result = &mut answer => result,
            () = cancel.cancelled() => {
                stream.cancel();
                answer.await
            }
        };
        stream.deliver(
            dispatch_id,
            result
                .map(InvocationReply::into_delivery)
                .map_err(|error| format!("dispatch failed: {error}")),
        );
    }
}

#[derive(Debug)]
pub struct InvocationReply {
    /// Echoed so a caller draining one channel for many dispatches can match
    /// a result to its dispatch; completions arrive out of order.
    pub dispatch_id: DispatchId,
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
    fn into_delivery(mut self) -> ReplyDelivery {
        // A completed guest may return any HTTP status. Only host-classified
        // failures discard the payload and all but the retry instruction.
        if self.completion != Completion::Done {
            self.body = bytes::Bytes::new();
            self.headers
                .retain(|(name, _)| name.eq_ignore_ascii_case("retry-after"));
        }
        ReplyDelivery {
            head: ReplyHead {
                status: self.status,
                headers: self.headers,
            },
            body: self.body,
            stream_error: self.trap,
        }
    }

    pub(super) fn with_retry_after(mut self) -> Self {
        self.headers.push((
            "retry-after".into(),
            isoplane_contracts::dispatch::OVERLOAD_RETRY_SECONDS.into(),
        ));
        self
    }
}

/// A single-use debug turn must release execution before a client can
/// retry. An ordinary kill only has to commit the breaker decision first.
pub(super) enum ReplyState {
    Waiting,
    AfterBreaker(Box<ReplyHandoff>),
    AfterTurn(Box<ReplyHandoff>),
    Sent,
}

impl ReplyState {
    pub(super) fn release(&mut self) -> Self {
        match self {
            // A failure before entry can answer after accounting finishes.
            Self::Waiting => Self::Waiting,
            _ => std::mem::replace(self, Self::Sent),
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

    /// Scripted callers wait on the same channel for both admission and
    /// execution. Only that adapter translates a refusal to an answer.
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn refuse_fixture(
        self,
        owner: &super::InvocationOwner,
        reason: super::Refusal,
    ) {
        let reply = match reason {
            super::Refusal::BreakerOpen | super::Refusal::BreakerCapacity => {
                let code = crate::execution_engine::accounting::refusal_label(reason);
                owner.failure_result(503, code)
            }
            super::Refusal::Cancelled
            | super::Refusal::Expired
            | super::Refusal::StaleTarget
            | super::Refusal::Forbidden
            | super::Refusal::Overloaded
            | super::Refusal::Capacity
            | super::Refusal::Unavailable => owner.failure_result(503, "shed").with_retry_after(),
        };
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
                dispatch_id = dispatch_id.number(),
                "the caller stopped waiting before its dispatch was answered"
            );
        }
    }
}
