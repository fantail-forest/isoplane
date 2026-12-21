//! Guest request and reply endpoints for one dispatch.
//! Execution takes the reply during settlement. Requester loss, failure,
//! and intentional body suppression stay distinct until then.
mod handles;
#[cfg(feature = "rust-guests")]
pub(super) use handles::PendingFetch;
#[cfg(feature = "test-util")]
pub use handles::Response;
pub use handles::ResponseError;
mod output;
mod reply;
pub use output::ReplyOutput;
mod upload;
pub use reply::{ReplySettlement, ReplyStream};
pub use upload::UploadReader;

use super::api::{Operation, OperationContext, OperationError, OperationResult, OperationValue};
use handles::ReplyHandles;
use isoplane_contracts::identity::{DispatchId, InvocationId};
use parking_lot::Mutex;
use std::sync::{Arc, OnceLock};

/// A nonzero label in a single instance. The table binds every issued
/// handle to its originating dispatch until collection or settlement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResponseHandle(std::num::NonZeroU32);

impl ResponseHandle {
    pub(super) fn from_guest(number: u32) -> Option<Self> {
        std::num::NonZeroU32::new(number).map(Self)
    }

    /// Encode the guest return value or numeric trace field.
    pub fn number(self) -> u32 {
        self.0.get()
    }
}

/// Per-dispatch endpoints, bound before execution can accept a guest call.
pub(super) struct Exchange {
    dispatch: DispatchId,
    invocation: Option<InvocationId>,
    upload: OnceLock<Arc<UploadReader>>,
    reply: Mutex<Option<Arc<ReplyStream>>>,
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.close_upload();
    }
}

impl Exchange {
    pub fn new(dispatch: DispatchId) -> Self {
        Self {
            dispatch,
            invocation: None,
            upload: OnceLock::new(),
            reply: Mutex::new(None),
        }
    }

    /// Bind both directions before a request becomes runnable. The transport
    /// and upload are transferred with the accepted invocation.
    pub(super) fn request(
        dispatch: DispatchId,
        invocation: InvocationId,
        upload: Option<Arc<UploadReader>>,
        reply: Option<Arc<ReplyStream>>,
    ) -> Self {
        Self {
            dispatch,
            invocation: Some(invocation),
            upload: upload.map(OnceLock::from).unwrap_or_default(),
            reply: Mutex::new(reply),
        }
    }

    pub(super) fn dispatch(&self) -> DispatchId {
        self.dispatch
    }

    pub(super) fn reply_for(&self, invocation: InvocationId) -> Option<Arc<ReplyStream>> {
        self.invocation.filter(|owner| *owner == invocation)?;
        self.reply()
    }

    #[cfg(feature = "test-util")]
    pub fn attach_upload(&self, body: Arc<UploadReader>) {
        if self.upload.set(body).is_err() {
            tracing::error!(dispatch = self.dispatch.number(), "duplicate upload");
        }
    }
    #[cfg(feature = "test-util")]
    pub fn attach_reply(&self, stream: Arc<ReplyStream>) {
        let mut current = self.reply.lock();
        if current.is_some() {
            tracing::error!(dispatch = self.dispatch.number(), "duplicate reply");
            return;
        }
        *current = Some(stream);
    }
    pub fn close_upload(&self) {
        if let Some(body) = self.upload.get() {
            body.close();
        }
    }
    pub fn reply(&self) -> Option<Arc<ReplyStream>> {
        self.reply.lock().clone()
    }
    pub fn take_reply(&self) -> Option<Arc<ReplyStream>> {
        self.reply.lock().take()
    }

    pub fn can_have_body(&self) -> Result<bool, OperationError> {
        self.upload
            .get()
            .ok_or(OperationError::Cancelled)?
            .can_have_body()
    }
}

/// One store's response handles and byte allowances. Platform calls pass
/// the exchange selected for this operation, even when a peer is running.
pub struct RequestStreams {
    replies: Mutex<ReplyHandles>,
}

impl RequestStreams {
    pub(super) fn new(count: usize, bytes: u64) -> Self {
        Self {
            replies: Mutex::new(ReplyHandles::new(count, bytes)),
        }
    }

    pub(super) fn owner(&self, handle: &ResponseHandle) -> Option<DispatchId> {
        self.replies.lock().get(*handle).map(|r| r.dispatch)
    }

    pub(super) fn end_dispatch(&self, owner: DispatchId) {
        self.replies.lock().end_dispatch(owner);
    }

    pub(super) fn clear(&self) {
        self.replies.lock().clear();
    }

    /// Verify the response named by the guest before consuming its result.
    pub fn is_foreign(&self, owner: DispatchId, handle: ResponseHandle) -> bool {
        self.replies.lock().is_foreign(owner, handle)
    }

    /// A final write can settle a parked dispatch even without a returned handle.
    pub fn finished_stream(&self, owner: DispatchId) -> Option<ResponseHandle> {
        self.replies.lock().finished_stream(owner)
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn retain_fetch(
        &self,
        req: isoplane_contracts::guest::calls::FetchRequest,
    ) -> Option<PendingFetch> {
        self.replies.lock().retain_fetch(req)
    }

    pub(super) fn finish(&self, handle: &ResponseHandle) -> Result<(), ResponseError> {
        self.replies.lock().finish(*handle)
    }

    pub(super) fn begin_read(exchange: &Exchange, operation: Operation, requested: i32) {
        let Some(max) = requested
            .try_into()
            .ok()
            .and_then(std::num::NonZeroU32::new)
        else {
            return operation.settle(Err(OperationError::Denied(
                "request body read size must be positive".into(),
            )));
        };
        let Some(source) = exchange.upload.get() else {
            return operation.settle(Err(OperationError::Denied(
                "request body reads require an HTTP dispatch".into(),
            )));
        };
        let mut read = match source.begin_read() {
            Ok(read) => read,
            Err(error) => return operation.settle(Err(error)),
        };
        let task = operation.spawn(move |completion| async move {
            let available = match read.available(max.get() as usize).await {
                Ok(0) => {
                    completion.settle(Ok(OperationValue::default()));
                    return;
                }
                Ok(bytes) => bytes,
                Err(error) => {
                    completion.settle(Err(error));
                    return;
                }
            };
            // A slow upload has not held a byte reservation while awaiting a frame.
            let grant = match completion.reserve_read(available).await {
                Ok(grant) => grant,
                Err(error) => {
                    completion.settle(Err(error));
                    return;
                }
            };
            let value = read.consume(grant.bytes()).map(|bytes| OperationValue {
                bytes,
                delivery: Some(Box::new(read)),
            });
            grant.complete(value);
        });
        source.attach_task(task);
    }

    pub(super) fn write(
        &self,
        exchange: &Exchange,
        operation: Operation,
        handle: &ResponseHandle,
        payload: &[u8],
    ) {
        let mut table = self.replies.lock();
        let Some(record) = table
            .get(*handle)
            .filter(|reply| reply.dispatch == exchange.dispatch)
        else {
            drop(table);
            return operation.settle(Err(OperationError::Cancelled));
        };
        if let Some(stream) = exchange
            .reply()
            .filter(|_| record.head.streaming && !record.finished)
        {
            let bytes = table.copy_stream_payload(payload);
            drop(table);
            let Some(bytes) = bytes else {
                return operation.settle(Err(OperationError::BufferLimit));
            };
            let write = stream.prepare(bytes);
            operation.spawn(move |completion| async move {
                completion.settle(write.send().await.and_then(written));
            });
            return;
        }
        let result = match table.write(*handle, payload) {
            Ok(n) => written(n),
            Err(ResponseError::BufferLimit) => Err(OperationError::BufferLimit),
            Err(error) => Err(OperationError::Stream(format!("resp_write: {error}"))),
        };
        drop(table);
        operation.settle(result);
    }

    /// Admit the bounded head in the handle table before publishing any bytes.
    pub(super) fn start(
        &self,
        exchange: &Exchange,
        payload: &[u8],
        context: Option<OperationContext>,
    ) -> Result<ResponseHandle, ResponseError> {
        let mut responses = self.replies.lock();
        let head = responses.decode_head(payload)?;
        let handle = responses.create(exchange.dispatch, head)?;
        if let Some(stream) = exchange.reply() {
            let response = responses
                .get(handle)
                .expect("inserted above while holding the table lock");
            if response.head.streaming {
                match stream.start(&response.head) {
                    Ok(()) => {
                        let body = responses
                            .take_body(handle)
                            .expect("the entry remains under the same lock");
                        if !body.is_empty() {
                            if let Some(runtime) = context {
                                let task = runtime.spawn(stream.prepare(body).send_initial());
                                stream.own_initial_write(task.abort_handle());
                            }
                        }
                    }
                    // The requester left before the guest could observe cancellation.
                    Err(OperationError::Cancelled) => {}
                    Err(error) => {
                        responses.take(handle);
                        tracing::warn!(
                            dispatch = exchange.dispatch.number(),
                            ?error,
                            "response start refused"
                        );
                        return Err(ResponseError::AlreadyFinished);
                    }
                }
            }
        }
        Ok(handle)
    }
}

#[cfg(feature = "test-util")]
impl RequestStreams {
    pub fn peek(&self, number: u32) -> Option<Response> {
        self.replies
            .lock()
            .get(ResponseHandle::from_guest(number)?)
            .cloned()
    }

    pub fn take(&self, number: u32) -> Option<Response> {
        self.replies
            .lock()
            .take(ResponseHandle::from_guest(number)?)
    }

    pub fn create(
        &self,
        dispatch: DispatchId,
        head: isoplane_contracts::guest::ResponseHead,
    ) -> Result<u32, ResponseError> {
        self.replies
            .lock()
            .create(dispatch, head)
            .map(ResponseHandle::number)
    }

    pub fn set_response_limits(&self, count: usize, bytes: u64) {
        *self.replies.lock() = ReplyHandles::new(count, bytes);
    }
}

fn written(count: usize) -> OperationResult {
    let bytes = postcard::to_allocvec(&(count as u32))
        .map_err(|error| OperationError::HostFailure(format!("encode: {error}")))?;
    Ok(OperationValue {
        bytes,
        delivery: None,
    })
}
