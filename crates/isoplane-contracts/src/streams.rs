use async_trait::async_trait;

use anyhow::Result;

/// Default queued-response high-water mark in bytes, independent of total response size.
pub const DEFAULT_RESPONSE_QUEUE_BYTES: usize = 256 * 1024;

/// An owned HTTP body. Dropping it releases its transport; dropping an unfinished
/// response also cancels its dispatch. A read error ends the body; `None` is EOF.
#[async_trait]
pub trait HttpBody: Send + 'static {
    /// Exact remaining bytes when the body is already complete; otherwise unknown.
    fn remaining_bytes(&self) -> Option<u64> {
        None
    }

    /// Read the next body chunk, or successful EOF; an error terminates the body.
    async fn read(&mut self) -> Result<Option<Vec<u8>>>;
}

/// Why HTTP framing ends a response without consuming its guest body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseDisposition {
    /// The request method or response status forbids a wire response body.
    NoBody,
}

/// A response body whose dispatch can be ended deliberately by HTTP framing.
#[async_trait]
pub trait HttpResponseBody: HttpBody {
    /// End without consuming body bytes and await the dispatch's terminal boundary.
    /// Dropping this operation before acknowledgement still cancels the requester.
    async fn finish(self: Box<Self>, disposition: ResponseDisposition) -> Result<()>;
}

/// Response metadata available before its body finishes.
pub struct Reply {
    /// Final HTTP response status.
    pub status: u16,
    /// Repeated application headers, validated by the proxy before transmission.
    pub headers: Vec<(String, String)>,
    /// Owned response body and its cancellation lifetime.
    pub body: Box<dyn HttpResponseBody>,
}

/// The address an egress check pinned for one outbound fetch.
#[cfg(feature = "rust-guests")]
#[derive(Debug, Clone)]
pub struct PinnedTarget {
    pub url: String,
    pub addr: std::net::SocketAddr,
}
