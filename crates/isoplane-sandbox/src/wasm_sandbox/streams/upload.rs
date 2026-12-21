#[cfg(test)]
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::wasm_sandbox::api::OperationError;
use isoplane_contracts::streams::Upload;
use parking_lot::Mutex;

struct Reader {
    body: Upload,
    remaining: Vec<u8>,
    offset: usize,
}

impl Reader {
    async fn fill(&mut self) -> Result<bool, OperationError> {
        while self.offset == self.remaining.len() {
            self.remaining = Vec::new();
            self.offset = 0;
            match self.body.read().await {
                Ok(Some(bytes)) => {
                    self.remaining = bytes;
                    self.offset = 0;
                }
                Ok(None) => return Ok(false),
                Err(error) => {
                    return Err(OperationError::Stream(format!("request upload: {error}")))
                }
            }
        }
        Ok(true)
    }

    fn read(&mut self, max_bytes: usize) -> Vec<u8> {
        let length = max_bytes.min(self.remaining.len() - self.offset);
        let bytes = self.remaining[self.offset..self.offset + length].to_vec();
        self.offset += length;
        bytes
    }
}

struct Open {
    reader: Option<Reader>,
    reading: bool,
    task: Option<tokio::task::AbortHandle>,
}
impl Drop for Open {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub struct UploadReader {
    can_have_body: bool,
    state: Mutex<Option<Open>>,
}

impl UploadReader {
    pub fn new(body: Upload) -> Arc<Self> {
        Arc::new(Self {
            can_have_body: body.possible(),
            state: Mutex::new(Some(Open {
                reader: Some(Reader {
                    body,
                    remaining: vec![],
                    offset: 0,
                }),
                reading: false,
                task: None,
            })),
        })
    }

    pub fn close(&self) {
        self.state.lock().take();
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.state
            .lock()
            .as_ref()
            .is_some_and(|state| state.reader.is_some() || state.reading)
    }

    pub fn can_have_body(&self) -> Result<bool, OperationError> {
        self.state
            .lock()
            .as_ref()
            .ok_or(OperationError::Cancelled)?;
        Ok(self.can_have_body)
    }

    pub fn begin_read(self: &Arc<Self>) -> Result<PendingRead, OperationError> {
        let mut guard = self.state.lock();
        let state = guard.as_mut().ok_or(OperationError::Cancelled)?;
        if state.reading {
            return Err(OperationError::Denied(
                "a request body read is already pending".into(),
            ));
        }
        state.reading = true;
        Ok(PendingRead {
            scope: self.clone(),
            reader: state.reader.take(),
            delivered: false,
            consumed: 0,
        })
    }

    pub(super) fn attach_task(&self, task: tokio::task::AbortHandle) {
        let mut state = self.state.lock();
        if let Some(state) = state.as_mut() {
            if state.reading {
                state.task = Some(task);
                return;
            }
        }
        task.abort();
    }
}

pub struct PendingRead {
    scope: Arc<UploadReader>,
    reader: Option<Reader>,
    delivered: bool,
    consumed: usize,
}
impl PendingRead {
    pub async fn available(&mut self, max_bytes: usize) -> Result<usize, OperationError> {
        let result = match &mut self.reader {
            Some(reader) => reader.fill().await,
            None => Ok(false),
        };
        match result {
            Ok(true) => {}
            Ok(false) => {
                self.reader = None;
            }
            Err(error) => {
                self.scope.close();
                self.reader = None;
                return Err(error);
            }
        }
        Ok(self.reader.as_ref().map_or(0, |reader| {
            max_bytes.min(reader.remaining.len() - reader.offset)
        }))
    }

    pub fn consume(&mut self, max_bytes: usize) -> Result<Vec<u8>, OperationError> {
        let bytes = self
            .reader
            .as_mut()
            .map_or_else(Vec::new, |reader| reader.read(max_bytes));
        self.consumed = bytes.len();
        if self.scope.state.lock().is_none() {
            return Err(OperationError::Cancelled);
        }
        Ok(bytes)
    }

    #[cfg(test)]
    async fn read_pending(&mut self, max_bytes: usize) -> Result<Vec<u8>, OperationError> {
        self.available(max_bytes).await?;
        self.consume(max_bytes)
    }

    #[cfg(test)]
    pub async fn read(mut self, max_bytes: NonZeroU32) -> Result<Vec<u8>, OperationError> {
        let bytes = self.read_pending(max_bytes.get() as usize).await?;
        self.delivered = true;
        Ok(bytes)
    }
}

impl crate::wasm_sandbox::api::ResultDelivery for PendingRead {
    fn delivered(&mut self) {
        self.delivered = true;
    }
}

impl Drop for PendingRead {
    fn drop(&mut self) {
        if !self.delivered {
            if let Some(reader) = &mut self.reader {
                reader.offset -= self.consumed;
            }
        }
        if let Some(state) = self.scope.state.lock().as_mut() {
            state.reader = self.reader.take();
            state.reading = false;
            state.task = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::streams::BodyReader;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Chunks(VecDeque<Vec<u8>>);
    #[async_trait::async_trait]
    impl BodyReader for Chunks {
        async fn read(
            &mut self,
        ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
            Ok(self.0.pop_front())
        }
    }

    #[tokio::test]
    async fn partial_request_reads_preserve_frame_remainders_and_repeated_eof() {
        let scope = UploadReader::new(isoplane_contracts::streams::Upload::new(
            true,
            Some(Box::new(Chunks(VecDeque::from([vec![], b"ABCD".to_vec()])))),
        ));
        for expected in [b"AB".to_vec(), b"CD".to_vec(), vec![], vec![]] {
            let actual = scope
                .begin_read()
                .expect("one reader")
                .read(NonZeroU32::new(2).expect("positive read size"))
                .await
                .expect("upload read");
            assert_eq!(
                actual, expected,
                "read size must not discard frame bytes or confuse an empty data frame with EOF"
            );
        }
        assert!(!scope.is_active(), "EOF must release the client transport");
        assert!(
            scope.can_have_body().expect("live HTTP request"),
            "body-presence metadata must remain stable after consumption"
        );
    }

    struct Gated {
        gate: Arc<tokio::sync::Notify>,
        dropped: Arc<AtomicBool>,
    }
    impl Drop for Gated {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }
    #[async_trait::async_trait]
    impl BodyReader for Gated {
        async fn read(
            &mut self,
        ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
            self.gate.notified().await;
            Ok(Some(b"late".to_vec()))
        }
    }

    #[tokio::test]
    async fn a_late_upload_read_cannot_restore_transport_into_a_closed_dispatch() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let scope = UploadReader::new(isoplane_contracts::streams::Upload::new(
            true,
            Some(Box::new(Gated {
                gate: gate.clone(),
                dropped: dropped.clone(),
            })),
        ));
        let read = scope
            .begin_read()
            .expect("first reader")
            .read(NonZeroU32::new(8).expect("positive read size"));
        tokio::pin!(read);
        assert!(
            futures::poll!(&mut read).is_pending(),
            "the upload must await the controlled client"
        );
        assert!(
            scope.is_active(),
            "the upload must stay active while a read is pending"
        );
        assert!(
            matches!(scope.begin_read(), Err(OperationError::Denied(_))),
            "a second reader must not steal an in-flight source"
        );
        scope.close();
        gate.notify_one();
        assert!(
            matches!(read.await, Err(OperationError::Cancelled)),
            "late completion must not revive a previous request"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "closed dispatch must release the upload transport"
        );
        assert!(
            !scope.is_active(),
            "late completion must leave the upload closed"
        );
    }

    #[tokio::test]
    async fn closing_a_request_scope_aborts_its_pending_upload_task() {
        let dropped = Arc::new(AtomicBool::new(false));
        let scope = UploadReader::new(isoplane_contracts::streams::Upload::new(
            true,
            Some(Box::new(Gated {
                gate: Arc::new(tokio::sync::Notify::new()),
                dropped: dropped.clone(),
            })),
        ));
        let read = scope.begin_read().expect("one reader");
        let task = tokio::spawn(read.read(NonZeroU32::new(1).expect("positive read size")));
        scope.attach_task(task.abort_handle());
        scope.close();
        assert!(
            task.await
                .expect_err("scope closure must abort the pending read")
                .is_cancelled(),
            "read task must have explicit cancellation ownership"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "aborting read must release the client transport"
        );
    }
    struct BrokenUpload(Arc<AtomicBool>);
    impl Drop for BrokenUpload {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    #[async_trait::async_trait]
    impl BodyReader for BrokenUpload {
        async fn read(
            &mut self,
        ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into())
        }
    }

    #[tokio::test]
    async fn a_transport_read_error_closes_upload_ownership_and_is_not_eof() {
        let dropped = Arc::new(AtomicBool::new(false));
        let source = UploadReader::new(isoplane_contracts::streams::Upload::new(
            true,
            Some(Box::new(BrokenUpload(dropped.clone()))),
        ));
        let result = source
            .begin_read()
            .expect("open source")
            .read(NonZeroU32::new(1).expect("positive read"))
            .await;
        assert!(
            matches!(result, Err(OperationError::Stream(_))),
            "a broken upload must produce an I/O failure instead of silently returning EOF"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "a failed upload read releases the transport immediately"
        );
        assert!(
            !source.is_active(),
            "a failed upload must release the transport"
        );
        assert!(
            matches!(source.begin_read(), Err(OperationError::Cancelled)),
            "a failed source cannot be revived by a later read"
        );
    }
}
