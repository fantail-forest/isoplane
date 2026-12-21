//! Guest request and reply endpoints for one dispatch.
//! Execution takes the reply during settlement. Requester loss, failure,
//! and intentional body suppression stay distinct until then.
pub mod handles;
mod output;
mod reply;
pub use output::ReplyOutput;
mod upload;
pub use reply::{ReplySettlement, ReplyStream};
pub use upload::UploadReader;

use super::api::{Operation, OperationContext, OperationValue};
use handles::{ReplyHandles, ResponseError};
use isoplane_contracts::guest::result::{FutureError, ResultRecord};
use isoplane_contracts::identity::{DispatchId, InvocationId};
use parking_lot::Mutex;
use std::sync::{Arc, OnceLock};

pub(super) struct RequestStreams {
    dispatch: DispatchId,
    invocation: Option<InvocationId>,
    upload: OnceLock<Arc<UploadReader>>,
    reply: Mutex<Option<Arc<ReplyStream>>>,
}

impl Drop for RequestStreams {
    fn drop(&mut self) {
        self.close_upload();
    }
}

impl RequestStreams {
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

    pub fn can_have_body(&self) -> Result<bool, FutureError> {
        self.upload
            .get()
            .ok_or(FutureError::Cancelled)?
            .can_have_body()
    }

    pub fn read(&self, operation: Operation, requested: u64) -> u64 {
        let Some(max) = (requested as i32)
            .try_into()
            .ok()
            .and_then(std::num::NonZeroU32::new)
        else {
            return operation.complete(ResultRecord::Err(FutureError::Denied(
                "request body read size must be positive".into(),
            )));
        };
        let Some(source) = self.upload.get() else {
            return operation.complete(ResultRecord::Err(FutureError::Denied(
                "request body reads require an HTTP dispatch".into(),
            )));
        };
        let mut read = match source.begin_read() {
            Ok(read) => read,
            Err(error) => return operation.complete(ResultRecord::Err(error)),
        };
        let completion = operation.clone();
        let task = operation.spawn(async move {
            let available = match read.prepare(max.get() as usize).await {
                Ok(0) => {
                    completion.complete(ResultRecord::Ok(Vec::new()));
                    return;
                }
                Ok(bytes) => bytes,
                Err(error) => {
                    completion.settle(OperationValue::stream(ResultRecord::Err(error)));
                    return;
                }
            };
            // A slow upload has not held a byte reservation while awaiting a frame.
            let grant = match completion.reserve_read(available).await {
                Ok(grant) => grant,
                Err(error) => {
                    completion.complete(ResultRecord::Err(error));
                    return;
                }
            };
            let value = read
                .consume(grant.bytes())
                .map(|bytes| OperationValue {
                    bytes,
                    delivery: Some(Box::new(read)),
                })
                .map_err(Into::into);
            grant.complete(value);
        });
        source.attach_task(task);
        operation.id()
    }

    pub fn write(
        &self,
        handles: &Mutex<ReplyHandles>,
        operation: Operation,
        handle: u32,
        payload: &[u8],
    ) -> u64 {
        let mut table = handles.lock();
        let Some(record) = table
            .get(handle)
            .filter(|reply| reply.dispatch == self.dispatch)
        else {
            return operation.complete(ResultRecord::Err(FutureError::Cancelled));
        };
        if let Some(stream) = self
            .reply()
            .filter(|_| record.head.streaming && !record.finished)
        {
            let bytes = table.copy_stream_payload(payload);
            drop(table);
            let Some(bytes) = bytes else {
                return operation.complete(ResultRecord::Err(FutureError::BufferLimit));
            };
            let write = stream.prepare(bytes);
            let completion = operation.clone();
            operation.spawn(async move {
                let result = write.send().await.map(|count| count as u32);
                completion.settle(OperationValue::stream(encode(result)));
            });
            return operation.id();
        }
        let result = match table.write(handle, payload) {
            Ok(n) => encode(Ok(n as u32)),
            Err(ResponseError::BufferLimit) => ResultRecord::Err(FutureError::BufferLimit),
            Err(error) => ResultRecord::Err(FutureError::Io(format!("resp_write: {error}"))),
        };
        drop(table);
        operation.settle(OperationValue::stream(result))
    }

    /// Admit the bounded head in the handle table before publishing any bytes.
    pub fn start(
        &self,
        handles: &Mutex<ReplyHandles>,
        payload: &[u8],
        context: Option<OperationContext>,
    ) -> Result<u32, ResponseError> {
        let mut responses = handles.lock();
        let head = responses.decode_head(payload)?;
        let handle = responses.create(self.dispatch, head)?;
        if let Some(stream) = self.reply() {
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
                    Err(FutureError::Cancelled) => {}
                    Err(error) => {
                        responses.take(handle);
                        tracing::warn!(
                            dispatch = self.dispatch.number(),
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

pub(crate) fn encode<T: serde::Serialize>(result: Result<T, FutureError>) -> ResultRecord {
    match result {
        Ok(value) => ResultRecord::ok(&value)
            .unwrap_or_else(|error| ResultRecord::Err(FutureError::Io(format!("encode: {error}")))),
        Err(error) => ResultRecord::Err(error),
    }
}
