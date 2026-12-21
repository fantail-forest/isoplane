use async_trait::async_trait;

/// Request metadata in transport order, before encoding a guest dispatch.
#[derive(Debug, PartialEq, Eq)]
pub struct HttpHead {
    pub method: String,
    /// URI including the original query.
    pub uri: String,
    /// Raw path, including any percent escapes.
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

impl From<HttpHead> for crate::guest::invocation::HttpRequest {
    fn from(head: HttpHead) -> Self {
        Self {
            method: head.method,
            url: head.uri,
            path: head.path,
            query: head.query,
            headers: head.headers,
        }
    }
}

impl From<crate::guest::invocation::HttpRequest> for HttpHead {
    fn from(request: crate::guest::invocation::HttpRequest) -> Self {
        Self {
            method: request.method,
            uri: request.url,
            path: request.path,
            query: request.query,
            headers: request.headers,
        }
    }
}

/// A possibility of payload is independent of its exact length. The reader
/// belongs to this invocation and cannot be rewound for a second attempt.
pub struct Upload {
    possible: bool,
    reader: Option<Box<dyn BodyReader>>,
}

impl Upload {
    /// Keep the framing signal even when the body has no bytes to read.
    pub fn new(possible: bool, reader: Option<Box<dyn BodyReader>>) -> Self {
        Self {
            possible,
            reader: reader.filter(|body| possible && body.remaining_bytes() != Some(0)),
        }
    }

    pub fn possible(&self) -> bool {
        self.possible
    }

    /// Exact remaining length, when the source knows it.
    pub fn remaining(&self) -> Option<u64> {
        self.reader
            .as_ref()
            .map_or(Some(0), |body| body.remaining_bytes())
    }

    /// Pull one frame. Release the source as soon as it ends or fails.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, StreamError> {
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let frame = reader.read().await;
        if !matches!(frame, Ok(Some(_))) {
            self.reader = None;
        }
        frame
    }
}

/// A failure at a request or reply endpoint. Once the head has been sent,
/// terminate a failed transfer without trying to replace the status.
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    #[error("stream closed")]
    Closed,
    #[error("invalid response head")]
    InvalidHead,
    #[error("response limit exceeded")]
    Quota,
    #[error("stream cancelled")]
    Cancelled,
    #[error("stream deadline elapsed")]
    Timeout,
    #[error("stream transport failed: {0}")]
    Transport(#[from] std::io::Error),
}

/// Default queued-response high-water mark in bytes, independent of total response size.
pub const DEFAULT_RESPONSE_QUEUE_BYTES: usize = 256 * 1024;

/// An owned HTTP body. Dropping it releases its transport; dropping an unfinished
/// response also cancels its dispatch. A read error ends the body; `None` is EOF.
#[async_trait]
pub trait BodyReader: Send + 'static {
    /// Exact remaining bytes when the body is already complete; otherwise unknown.
    fn remaining_bytes(&self) -> Option<u64> {
        None
    }

    /// Read the next body chunk, or successful EOF; an error terminates the body.
    async fn read(&mut self) -> Result<Option<Vec<u8>>, StreamError>;
}

/// Why HTTP framing ends a response without consuming its guest body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// The request method or response status forbids a wire response body.
    NoBody,
}

/// A response body whose dispatch can be ended deliberately by HTTP framing.
#[async_trait]
pub trait ReplyReader: BodyReader {
    /// End without consuming body bytes and await the dispatch's terminal boundary.
    /// Dropping this operation before acknowledgement still cancels the requester.
    async fn finish(self: Box<Self>, disposition: Disposition) -> Result<(), StreamError>;
}

/// The guest's intended response before HTTP validation and framing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// A one-shot response reader, retained independently of the terminal receiver.
pub struct Reply {
    head: ReplyHead,
    body: Box<dyn ReplyReader>,
}

impl Reply {
    /// Bind the response metadata and the only reader for this reply.
    pub fn new(head: ReplyHead, body: impl ReplyReader) -> Self {
        Self {
            head,
            body: Box::new(body),
        }
    }

    pub fn head(&self) -> &ReplyHead {
        &self.head
    }

    /// Exact unread length, when known to the producer.
    pub fn remaining(&self) -> Option<u64> {
        self.body.remaining_bytes()
    }

    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, StreamError> {
        self.body.read().await
    }

    /// Give up the body and wait for the producer to acknowledge suppression.
    pub async fn finish(self, disposition: Disposition) -> Result<(), StreamError> {
        self.body.finish(disposition).await
    }
}
