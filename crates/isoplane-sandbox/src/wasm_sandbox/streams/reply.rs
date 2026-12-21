use isoplane_contracts::identity::DispatchId;
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

use crate::wasm_sandbox::api::OperationError;
use async_trait::async_trait;
use isoplane_contracts::guest::invocation::ResponseHead;
use isoplane_contracts::streams::{BodyReader, Disposition, Reply, ReplyReader};
use parking_lot::Mutex;
use tokio::sync::Notify;

use isoplane_contracts::streams::{ReplyHead, StreamError};

/// The reason the requester asks the execution owner to settle a reply.
/// Suppression remains provisional until the boundary acknowledges it.
#[derive(Clone, Debug)]
pub enum ReplyEnd {
    Suppressed(ReplyHead),
    Disconnected,
    Failed(String),
}

impl ReplyEnd {
    pub fn cancels_dispatch(&self) -> bool {
        matches!(self, Self::Disconnected | Self::Failed(_))
    }
}

#[derive(Default)]
struct State {
    head: Option<ReplyHead>,
    buffered_body: bytes::Bytes,
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    remaining_bytes: Option<u64>,
    pending_bytes: usize,
    queued_peak_bytes: usize,
    pending_peak_bytes: usize,
    finished: bool,
    /// The requester has read the end of the body.
    read_to_end: bool,
    closing: bool,
    write_turn: u64,
    next_write: u64,
    end: Option<ReplyEnd>,
    settled: bool,
    initial_write: Option<tokio::task::AbortHandle>,
}

impl State {
    fn suppressed(&self) -> bool {
        matches!(self.end, Some(ReplyEnd::Suppressed(_)))
    }

    fn interrupted(&self) -> bool {
        self.end.as_ref().is_some_and(ReplyEnd::cancels_dispatch)
    }

    fn check_reader(&self) -> Result<(), StreamError> {
        match &self.end {
            Some(ReplyEnd::Disconnected) => Err(StreamError::Cancelled),
            Some(ReplyEnd::Failed(error)) => Err(StreamError::Failed(error.clone())),
            _ => Ok(()),
        }
    }

    fn discard_body(&mut self) {
        self.buffered_body = bytes::Bytes::new();
        self.chunks.clear();
        self.queued_bytes = 0;
        if let Some(task) = self.initial_write.take() {
            task.abort();
        }
    }

    /// Whether the requester has the whole response: it read the end of the
    /// body, every byte of a known-length body, or a settled bodyless response.
    fn delivered(&self) -> bool {
        self.read_to_end || self.remaining_bytes == Some(0) || (self.suppressed() && self.settled)
    }
}

/// The execution owner's answer. After a head is published only a
/// committed stream failure can still reach the reader.
pub struct ReplyDelivery {
    pub head: ReplyHead,
    pub body: bytes::Bytes,
    pub stream_error: Option<String>,
}

pub struct ReplyStream {
    state: Mutex<State>,
    queue_bytes: usize,
    readable: Notify,
    writable: Notify,
    on_end: OnceLock<Box<dyn Fn(ReplyEnd) + Send + Sync>>,
}

impl ReplyStream {
    pub fn new(queue_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            queue_bytes,
            readable: Notify::new(),
            writable: Notify::new(),
            on_end: OnceLock::new(),
        })
    }

    pub fn on_end_requested(&self, callback: Box<dyn Fn(ReplyEnd) + Send + Sync>) {
        if self.on_end.set(callback).is_err() {
            tracing::error!("response cancellation owner was assigned twice");
            return;
        }
        self.notify_owner();
    }

    fn notify_owner(&self) {
        if let Some(callback) = self.on_end.get() {
            let reason = {
                let state = self.state.lock();
                if state.settled {
                    return;
                }
                state.end.clone()
            };
            if let Some(reason) = reason {
                callback(reason);
            }
        }
    }

    pub fn requested_end(&self) -> Option<ReplyEnd> {
        self.state.lock().end.clone()
    }

    pub fn settlement(self: Arc<Self>) -> ReplySettlement {
        ReplySettlement(self)
    }

    fn acknowledge_settlement(&self) {
        self.state.lock().settled = true;
        self.readable.notify_waiters();
    }

    fn request_disposition(&self, disposition: Disposition) {
        let mut state = self.state.lock();
        match disposition {
            Disposition::NoBody if state.end.is_none() => {
                state.end = state.head.clone().map(ReplyEnd::Suppressed);
            }
            Disposition::NoBody => {}
        }
        state.discard_body();
        drop(state);
        self.writable.notify_waiters();
        self.notify_owner();
    }

    async fn await_settlement(&self) -> Result<(), StreamError> {
        loop {
            let changed = self.readable.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state.lock();
                if state.settled {
                    return state.check_reader();
                }
            }
            changed.await;
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn is_cancelled(&self) -> bool {
        matches!(self.requested_end(), Some(ReplyEnd::Disconnected))
    }

    pub(super) fn start(&self, head: &ResponseHead) -> Result<(), OperationError> {
        self.publish(
            ReplyHead {
                status: head.status,
                headers: head.headers.clone(),
            },
            (!head.streaming).then_some(head.body.len() as u64),
            None,
        )
    }

    fn start_buffered(
        &self,
        status: u16,
        headers: Vec<(String, String)>,
        body: bytes::Bytes,
    ) -> Result<(), OperationError> {
        self.publish(
            ReplyHead { status, headers },
            Some(body.len() as u64),
            Some(body),
        )
    }

    fn publish(
        &self,
        head: ReplyHead,
        remaining: Option<u64>,
        body: Option<bytes::Bytes>,
    ) -> Result<(), OperationError> {
        let mut state = self.state.lock();
        if matches!(state.end, Some(ReplyEnd::Disconnected)) {
            return Err(OperationError::Cancelled);
        }
        if state.head.is_some() || state.finished {
            return Err(OperationError::Denied(
                "a response has already started".into(),
            ));
        }
        state.head = Some(head);
        state.remaining_bytes = remaining;
        if let Some(body) = body {
            state.buffered_body = body;
            state.finished = true;
        }
        drop(state);
        self.readable.notify_waiters();
        Ok(())
    }

    pub(super) fn send_initial(
        self: &Arc<Self>,
        body: bytes::Bytes,
        executor: super::OperationExecutor,
    ) {
        if body.is_empty() {
            return;
        }
        self.own_initial_write(executor.spawn(self.prepare(body).send_initial()));
    }

    fn own_initial_write(&self, task: tokio::task::AbortHandle) {
        let mut state = self.state.lock();
        if state.end.is_some() {
            task.abort();
        } else {
            state.initial_write = Some(task);
        }
    }

    pub fn finish(&self) {
        let mut state = self.state.lock();
        state.closing = true;
        state.finished = state.end.is_some() || state.pending_bytes == 0;
        drop(state);
        self.readable.notify_waiters();
        self.writable.notify_waiters();
    }

    fn fail_locked(state: &mut State, error: String) -> bool {
        // Settlement fixes the response's outcome; a failure after it, such as
        // the guest trapping once a no-body response was final, cannot change it.
        let first = !state.settled && !state.interrupted();
        if first {
            state.end = Some(ReplyEnd::Failed(error));
        }
        state.finished = true;
        if let Some(task) = state.initial_write.take() {
            task.abort();
        }
        first
    }

    fn notify_change(&self, notify_owner: bool) {
        self.readable.notify_waiters();
        self.writable.notify_waiters();
        if notify_owner {
            self.notify_owner();
        }
    }

    pub fn fail(&self, error: String) {
        let notify_owner = Self::fail_locked(&mut self.state.lock(), error);
        self.notify_change(notify_owner);
    }

    pub fn cancel(&self) {
        let mut state = self.state.lock();
        // Letting go of a response it already has ends nothing: work the
        // dispatch left running after its response carries on.
        if state.delivered() || matches!(state.end, Some(ReplyEnd::Disconnected)) {
            return;
        }
        let first = !state.interrupted();
        let notify_owner = first && !state.settled && (!state.finished || state.suppressed());
        if first {
            state.end = Some(ReplyEnd::Disconnected);
        }
        state.discard_body();
        drop(state);
        self.notify_change(notify_owner);
    }

    pub async fn exchange(self: &Arc<Self>) -> Result<Reply, StreamError> {
        let reader = StreamingBody {
            transport: self.clone(),
        };
        loop {
            let changed = self.readable.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state.lock();
                if let Some(head) = &state.head {
                    return Ok(Reply {
                        head: head.clone(),
                        body: Box::new(reader),
                    });
                }
                state.check_reader()?;
            }
            changed.await;
        }
    }

    pub(super) fn prepare(self: &Arc<Self>, bytes: impl Into<bytes::Bytes>) -> PendingWrite {
        PendingWrite::new(self.clone(), bytes.into(), &mut self.state.lock())
    }

    /// Complete the response channel. Without a registered execution owner
    /// (for example, refusal before first entry) no later settlement will arrive.
    pub fn deliver(&self, dispatch_id: DispatchId, answer: Result<ReplyDelivery, String>) {
        match answer {
            Err(error) => self.fail(error),
            Ok(answer) if self.has_started() => {
                if let Some(error) = answer.stream_error {
                    self.fail(error);
                }
            }
            Ok(answer) => {
                if let Err(error) =
                    self.start_buffered(answer.head.status, answer.head.headers, answer.body)
                {
                    self.fail(format!("buffered response: {error:?}"));
                }
            }
        }
        if self.on_end.get().is_none() {
            self.acknowledge_settlement();
        }

        let state = self.state.lock();
        tracing::debug!(
            dispatch_id = dispatch_id.number(),
            response_queued_peak_bytes = state.queued_peak_bytes,
            response_pending_write_peak_bytes = state.pending_peak_bytes,
            response_queued_bytes = state.queued_bytes,
            response_pending_write_bytes = state.pending_bytes,
            "HTTP response buffer ownership"
        );
    }

    pub fn has_started(&self) -> bool {
        self.state.lock().head.is_some()
    }
    #[cfg(test)]
    fn failure(&self) -> Option<String> {
        match self.requested_end() {
            Some(ReplyEnd::Failed(error)) => Some(error),
            _ => None,
        }
    }

    async fn write(self: &Arc<Self>, mut pending: PendingWrite) -> Result<usize, OperationError> {
        let count = pending.bytes.len();
        let mut offset = 0;
        loop {
            let changed = self.writable.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock();
                if matches!(state.end, Some(ReplyEnd::Disconnected)) {
                    return Err(OperationError::Cancelled);
                }
                if state.suppressed() {
                    break;
                }
                if state.finished {
                    return Err(OperationError::Stream("response already finished".into()));
                }
                if state.write_turn == pending.ticket && offset == count {
                    break;
                }
                let available = if state.write_turn == pending.ticket {
                    self.queue_bytes.saturating_sub(state.queued_bytes)
                } else {
                    0
                };
                let length = available.min(count - offset);
                if length != 0 {
                    state
                        .chunks
                        .push_back(pending.bytes[offset..offset + length].to_vec());
                    state.queued_bytes += length;
                    state.queued_peak_bytes = state.queued_peak_bytes.max(state.queued_bytes);
                    offset += length;
                    self.readable.notify_waiters();
                }
            }
            if offset == count && self.state.lock().write_turn == pending.ticket {
                break;
            }
            changed.await;
        }
        pending.completed = true;
        self.state.lock().write_turn += 1;
        self.writable.notify_waiters();
        Ok(count)
    }
}

pub(super) struct PendingWrite {
    transport: Arc<ReplyStream>,
    bytes: bytes::Bytes,
    ticket: u64,
    completed: bool,
}
impl PendingWrite {
    fn new(transport: Arc<ReplyStream>, bytes: bytes::Bytes, state: &mut State) -> Self {
        state.pending_bytes += bytes.len();
        state.pending_peak_bytes = state.pending_peak_bytes.max(state.pending_bytes);
        let ticket = state.next_write;
        state.next_write += 1;
        Self {
            transport,
            bytes,
            ticket,
            completed: false,
        }
    }

    pub(super) async fn send(self) -> Result<usize, OperationError> {
        let transport = self.transport.clone();
        transport.write(self).await
    }

    /// Sends the body a response began with. Nothing reads the result: a
    /// write that ends unacknowledged fails the response as it is dropped,
    /// unless the requester left, which is already how the response ended.
    async fn send_initial(self) {
        let transport = self.transport.clone();
        drop(transport.write(self).await);
    }
}
impl Drop for PendingWrite {
    fn drop(&mut self) {
        let notify_owner = {
            let mut state = self.transport.state.lock();
            state.pending_bytes -= self.bytes.len();
            if state.closing && state.pending_bytes == 0 {
                state.finished = true;
            }
            if !self.completed && state.end.is_none() {
                ReplyStream::fail_locked(
                    &mut state,
                    "a response write was cancelled before acknowledgement".into(),
                )
            } else {
                false
            }
        };
        self.transport.notify_change(notify_owner);
    }
}

pub struct ReplySettlement(Arc<ReplyStream>);

impl Drop for ReplySettlement {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.fail("host panic during response cleanup".into());
        }
        self.0.acknowledge_settlement();
    }
}

struct StreamingBody {
    transport: Arc<ReplyStream>,
}
#[async_trait]
impl BodyReader for StreamingBody {
    fn remaining_bytes(&self) -> Option<u64> {
        self.transport.state.lock().remaining_bytes
    }

    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        loop {
            let changed = self.transport.readable.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.transport.state.lock();
                if !state.buffered_body.is_empty() {
                    let count = self.transport.queue_bytes.min(state.buffered_body.len());
                    let chunk = state.buffered_body.split_to(count);
                    state.remaining_bytes = Some(state.buffered_body.len() as u64);
                    if state.buffered_body.is_empty() {
                        state.buffered_body = bytes::Bytes::new();
                    }
                    return Ok(Some(chunk.into()));
                }
                if let Some(bytes) = state.chunks.pop_front() {
                    state.queued_bytes -= bytes.len();
                    if let Some(remaining) = &mut state.remaining_bytes {
                        *remaining -= bytes.len() as u64;
                    }
                    self.transport.writable.notify_waiters();
                    return Ok(Some(bytes));
                }
                state.check_reader()?;
                if state.finished {
                    state.read_to_end = true;
                    return Ok(None);
                }
            }
            changed.await;
        }
    }
}
#[async_trait]
impl ReplyReader for StreamingBody {
    async fn finish(
        self: Box<Self>,
        disposition: Disposition,
    ) -> Result<(), isoplane_contracts::streams::StreamError> {
        self.transport.request_disposition(disposition);
        self.transport.await_settlement().await
    }
}

impl Drop for StreamingBody {
    fn drop(&mut self) {
        self.transport.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn stream(queue_bytes: usize) -> Arc<ReplyStream> {
        let stream = ReplyStream::new(queue_bytes);
        stream
            .start(&ResponseHead {
                status: 200,
                headers: vec![],
                body: vec![],
                streaming: true,
            })
            .expect("the fixture response must start");
        stream
    }

    #[tokio::test]
    async fn buffered_delivery_holds_capacity_until_the_last_read_or_disconnect() {
        use crate::wasm_sandbox::streams::handles::ReplyHandles;
        let table = ReplyHandles::new(1, 4);
        for drain in [false, true] {
            let transport = ReplyStream::new(2);
            let body = table.copy_stream_payload(b"abcd").unwrap();
            transport.start_buffered(200, vec![], body).unwrap();
            let mut exchange = transport.exchange().await.unwrap();
            assert_eq!(
                exchange.body.read().await.unwrap().as_deref(),
                Some(&b"ab"[..])
            );
            assert!(table.copy_stream_payload(b"x").is_none());
            if drain {
                assert_eq!(
                    exchange.body.read().await.unwrap().as_deref(),
                    Some(&b"cd"[..])
                );
                assert!(table.copy_stream_payload(b"abcd").is_some());
            }
            drop(exchange);
            assert!(table.copy_stream_payload(b"abcd").is_some());
        }
    }

    #[tokio::test]
    async fn concurrent_streams_charge_initial_and_pending_payloads_to_the_same_instance() {
        use crate::wasm_sandbox::streams::handles::ReplyHandles;

        let first = stream(8);
        let second = stream(8);
        let mut table = ReplyHandles::new(
            1,
            (std::mem::size_of::<crate::wasm_sandbox::streams::handles::Response>() + 4) as u64,
        );
        let handle = table
            .create(
                DispatchId::from_number(1),
                ResponseHead {
                    status: 200,
                    headers: vec![],
                    body: vec![1; 3],
                    streaming: true,
                },
            )
            .unwrap();
        let initial = first.prepare(table.take_body(handle).unwrap());
        assert!(table.copy_stream_payload(&[2; 2]).is_none());
        let next = second.prepare(table.copy_stream_payload(&[3]).unwrap());
        assert_eq!(initial.send().await, Ok(3));
        let cancelled = first.prepare(table.copy_stream_payload(&[4; 3]).unwrap());
        assert!(table.copy_stream_payload(&[5]).is_none());
        drop(cancelled);
        assert_eq!(next.send().await, Ok(1));
        assert_eq!(
            second
                .prepare(table.copy_stream_payload(&[6; 4]).unwrap())
                .send()
                .await,
            Ok(4)
        );
    }

    #[tokio::test]
    async fn no_body_completion_waits_for_terminal_cleanup_without_consuming_bytes() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let mut write = Box::pin(stream.prepare(b"suppressed".to_vec()).send());
        assert!(
            futures::poll!(&mut write).is_pending(),
            "the original body must be blocked by queue capacity"
        );
        let mut finish = Box::pin(response.body.finish(Disposition::NoBody));
        assert!(
            futures::poll!(&mut finish).is_pending(),
            "framing must wait for the host's terminal boundary"
        );
        assert_eq!(
            write.await.expect("suppressed write acknowledgement"),
            10,
            "body suppression accepts the original write without transmitting it"
        );
        assert_eq!(
            stream.state.lock().queued_bytes,
            0,
            "no-body framing must release queued wire data"
        );
        stream.finish();
        assert!(
            futures::poll!(&mut finish).is_pending(),
            "guest completion alone must not precede dispatch cleanup"
        );
        drop(stream.clone().settlement());
        finish.await.expect("bodyless dispatch completed normally");
        assert!(
            !stream.is_cancelled(),
            "successful body suppression is not cancellation"
        );
        assert_eq!(
            stream.prepare(b"later".to_vec()).send().await,
            Ok(5),
            "writes after body suppression must still succeed"
        );
        assert!(
            stream.failure().is_none(),
            "discarding protocol-forbidden bytes must not become a response write failure"
        );
    }

    #[tokio::test]
    async fn dropping_a_no_body_waiter_still_cancels_the_requester() {
        let stream = stream(1);
        let signals = Arc::new(AtomicU64::new(0));
        let observed = signals.clone();
        stream.on_end_requested(Box::new(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
        }));
        let response = stream.exchange().await.expect("response headers");
        let mut finish = Box::pin(response.body.finish(Disposition::NoBody));
        assert!(
            futures::poll!(&mut finish).is_pending(),
            "the terminal acknowledgement must still be outstanding"
        );
        stream.finish();
        drop(finish);
        assert!(
            stream.is_cancelled(),
            "dropping the framing waiter must preserve generic requester cancellation"
        );
        assert_eq!(
            signals.load(Ordering::Relaxed),
            2,
            "a waiter dropped during cleanup must notify its owner even after response finish"
        );
    }

    #[tokio::test]
    async fn a_trap_before_no_body_acknowledgement_remains_a_failure() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let mut finish = Box::pin(response.body.finish(Disposition::NoBody));
        assert!(
            futures::poll!(&mut finish).is_pending(),
            "the guest slice must still be pending"
        );
        stream.fail("same-slice trap".into());
        assert!(
            futures::poll!(&mut finish).is_pending(),
            "a failed slice must also await its cleanup boundary"
        );
        drop(stream.clone().settlement());
        assert!(
            finish.await.is_err(),
            "a trap must not be relabelled successful no-body completion"
        );
    }

    #[tokio::test]
    async fn finishing_a_retained_settled_body_does_not_notify_its_old_owner() {
        let stream = stream(1);
        let signals = Arc::new(AtomicU64::new(0));
        let observed = signals.clone();
        stream.on_end_requested(Box::new(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
        }));
        let response = stream.exchange().await.expect("response headers");
        let mut write = Box::pin(stream.prepare(b"old-body".to_vec()).send());
        assert!(
            futures::poll!(&mut write).is_pending(),
            "the completed guest may still have a buffered body awaiting its reader"
        );
        stream.finish();
        drop(stream.clone().settlement());
        response
            .body
            .finish(Disposition::NoBody)
            .await
            .expect("already settled response");
        drop(write);
        stream.fail("late writer failure".into());
        assert_eq!(
            signals.load(Ordering::Relaxed),
            0,
            "late body disposition, drop and writer failure must not wake a reused instance"
        );
        assert_eq!(
            stream.state.lock().queued_bytes,
            0,
            "the old body's queued bytes must still be released"
        );
        assert_eq!(
            stream.state.lock().pending_bytes,
            0,
            "the old body's pending write must still be released"
        );
    }

    #[tokio::test]
    async fn an_already_settled_failure_does_not_strand_a_no_body_waiter() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        stream.fail("earlier trap".into());
        drop(stream.clone().settlement());
        let mut finish = Box::pin(response.body.finish(Disposition::NoBody));
        assert!(
            matches!(futures::poll!(&mut finish), std::task::Poll::Ready(Err(_))),
            "framing after a terminal failure must receive that outcome immediately"
        );
    }

    #[tokio::test]
    async fn a_write_waits_for_queue_capacity_and_acknowledges_its_entire_payload() {
        let stream = stream(4);
        let mut response = stream
            .exchange()
            .await
            .expect("response headers must be published");
        let write = stream.prepare(b"abcdefgh".to_vec()).send();
        tokio::pin!(write);
        assert!(
            futures::poll!(&mut write).is_pending(),
            "a full transport queue must park the writer"
        );
        assert_eq!(
            stream.state.lock().queued_bytes,
            4,
            "queued bytes must obey the configured high-water mark"
        );
        assert_eq!(
            response.body.read().await.expect("first read"),
            Some(b"abcd".to_vec()),
            "the requester must receive the first segment before write acknowledgement"
        );
        assert_eq!(
            write.await.expect("full write"),
            8,
            "the acknowledgement must cover the whole submitted write"
        );
        stream.finish();
        assert_eq!(
            response.body.read().await.expect("second read"),
            Some(b"efgh".to_vec()),
            "finish must retain queued response bytes"
        );
        assert_eq!(
            response.body.read().await.expect("EOF"),
            None,
            "finished responses must end after their last byte"
        );
    }

    #[tokio::test]
    async fn cancelling_an_earlier_write_fails_later_tickets_instead_of_stranding_them() {
        let stream = stream(1);
        let mut first = Box::pin(stream.prepare(b"first".to_vec()).send());
        let mut second = Box::pin(stream.prepare(b"second".to_vec()).send());
        assert!(
            futures::poll!(&mut first).is_pending(),
            "the first write must fill the queue"
        );
        assert!(
            futures::poll!(&mut second).is_pending(),
            "the next write must await its predecessor"
        );
        drop(first);
        assert!(
            matches!(futures::poll!(&mut second), std::task::Poll::Ready(Err(_))),
            "a cancelled predecessor must fail the response rather than strand the next ticket"
        );
        assert_eq!(
            stream.state.lock().pending_bytes,
            0,
            "cancelled write payloads must release their ownership"
        );
    }

    #[tokio::test]
    async fn letting_go_of_a_body_read_to_its_end_cancels_nothing() {
        let stream = stream(16);
        let ended = Arc::new(AtomicU64::new(0));
        let signal = ended.clone();
        stream.on_end_requested(Box::new(move |_| {
            signal.fetch_add(1, Ordering::Relaxed);
        }));
        let mut response = stream.exchange().await.expect("response headers");
        stream
            .prepare(b"body".to_vec())
            .send()
            .await
            .expect("the body must be accepted");
        stream.finish();
        assert_eq!(
            response.body.read().await.expect("body chunk"),
            Some(b"body".to_vec())
        );
        assert_eq!(response.body.read().await.expect("end of body"), None);
        drop(response);
        assert!(
            !stream.is_cancelled(),
            "a requester with the whole response has not cancelled it"
        );
        assert_eq!(
            ended.load(Ordering::Relaxed),
            0,
            "the dispatch must not be asked to end"
        );
    }

    #[tokio::test]
    async fn letting_go_of_every_byte_of_a_sized_body_cancels_nothing() {
        let stream = ReplyStream::new(16);
        stream
            .start(&ResponseHead {
                status: 200,
                headers: vec![],
                body: b"sized".to_vec(),
                streaming: false,
            })
            .expect("the fixture response must start");
        let mut response = stream.exchange().await.expect("response headers");
        stream
            .prepare(b"sized".to_vec())
            .send()
            .await
            .expect("the body must be accepted");
        assert_eq!(
            response.body.read().await.expect("body"),
            Some(b"sized".to_vec())
        );
        drop(response);
        assert!(
            !stream.is_cancelled(),
            "a requester that read every byte it was told of has the whole response"
        );
    }

    #[tokio::test]
    async fn a_late_dispatch_failure_cannot_replace_a_disconnected_reply() {
        let stream = stream(1);
        let mut response = stream.exchange().await.expect("response headers");
        stream.cancel();
        stream.fail("dispatch stopped during cleanup".into());
        assert!(matches!(
            response.body.read().await,
            Err(StreamError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn requester_cancellation_before_writer_disposal_stays_cancellation() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let pending = stream.prepare(b"pending".to_vec());
        drop(response);
        drop(pending);
        assert!(
            stream.is_cancelled(),
            "requester loss must cancel its transport"
        );
        assert!(
            stream.failure().is_none(),
            "disposing cancelled work must not replace requester loss with writer failure"
        );
        assert_eq!(
            stream.state.lock().pending_bytes,
            0,
            "cancelled payload ownership must be released"
        );
    }

    #[tokio::test]
    async fn writer_abandonment_before_requester_loss_retains_the_failure() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let pending = stream.prepare(b"pending".to_vec());
        drop(pending);
        let failure = stream.failure();
        assert!(
            failure.is_some(),
            "abandoning an active write must fail its response"
        );
        drop(response);
        assert_eq!(
            stream.failure(),
            failure,
            "later requester loss must preserve the existing writer failure"
        );
    }

    #[tokio::test]
    async fn dropping_the_response_releases_a_blocked_write_payload() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let mut write = Box::pin(stream.prepare(b"blocked".to_vec()).send());
        assert!(
            futures::poll!(&mut write).is_pending(),
            "the write must be blocked by the unread queue"
        );
        drop(response);
        assert!(
            matches!(
                futures::poll!(&mut write),
                std::task::Poll::Ready(Err(OperationError::Cancelled))
            ),
            "dropping a response must cancel its blocked writer"
        );
        assert_eq!(
            stream.state.lock().pending_bytes,
            0,
            "body drop must release pending payload ownership"
        );
        assert_eq!(
            stream.state.lock().queued_bytes,
            0,
            "body drop must release queued payload ownership"
        );
    }

    #[tokio::test]
    async fn an_initial_body_first_sent_after_the_requester_left_does_not_fail_the_response() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let initial = stream.prepare(b"AB".to_vec()).send_initial();
        drop(response);
        initial.await;
        assert!(
            stream.is_cancelled(),
            "dropping the response is the requester leaving"
        );
        assert_eq!(
            stream.failure(),
            None,
            "the requester leaving must stay the response's outcome"
        );
    }

    #[tokio::test]
    async fn finishing_preserves_an_initial_body_that_is_still_waiting_for_capacity() {
        let stream = stream(1);
        let mut response = stream.exchange().await.expect("response headers");
        let mut initial = Box::pin(stream.prepare(b"AB".to_vec()).send());
        assert!(
            futures::poll!(&mut initial).is_pending(),
            "the initial body must exceed the queue"
        );
        stream.finish();
        assert_eq!(
            response.body.read().await.expect("initial chunk"),
            Some(b"A".to_vec()),
            "finish must not discard an initial body"
        );
        assert_eq!(
            initial.await.expect("initial body drain"),
            2,
            "the whole initial body must be queued"
        );
        assert_eq!(
            response.body.read().await.expect("final chunk"),
            Some(b"B".to_vec()),
            "the remaining initial body must arrive"
        );
        assert_eq!(
            response.body.read().await.expect("EOF"),
            None,
            "initial body completion must release EOF"
        );
    }
    #[tokio::test]
    async fn dropping_a_failed_body_clears_queued_bytes_and_aborts_its_initial_writer() {
        let stream = stream(1);
        let response = stream.exchange().await.expect("response headers");
        let mut initial = Box::pin(stream.prepare(b"AB".to_vec()).send());
        assert!(
            futures::poll!(&mut initial).is_pending(),
            "the initial payload must await queue space"
        );
        let task = tokio::spawn(initial);
        stream.own_initial_write(task.abort_handle());
        stream.fail("guest trapped after headers".into());
        drop(response);
        assert!(
            task.await
                .expect_err("the failed transport must abort its owned task")
                .is_cancelled(),
            "initial writer cancellation must be explicit"
        );
        let state = stream.state.lock();
        assert_eq!(
            state.pending_bytes, 0,
            "failure must release pending payload ownership"
        );
        assert_eq!(
            state.queued_bytes, 0,
            "dropping a failed body must release queued ownership"
        );
    }
}
