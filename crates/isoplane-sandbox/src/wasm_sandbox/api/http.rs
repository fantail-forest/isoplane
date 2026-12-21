use super::DenyReason;
use super::ResponseBody;

/// The origin of a fetch failure survives until the operation reports it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("destination denied: {0}")]
    Denied(DenyReason),
    #[error("network: {0}")]
    Network(String),
    #[error("no such response body")]
    NotFound,
    #[error("response exceeds byte allowance")]
    BufferLimit,
    #[error("request cancelled")]
    Cancelled,
    #[error("transport: {0}")]
    Transport(String),
}

/// An outbound HTTP response before its body is assigned a guest handle.
pub struct OutboundResponse {
    /// The upstream response status.
    pub status: u16,
    /// The upstream response headers.
    pub headers: Vec<(String, String)>,
    /// Inline bytes or an owned streaming body.
    pub body: OutboundBody,
}

/// Body storage owned by the caller of the HTTP transport.
pub enum OutboundBody {
    /// A fully collected response.
    Inline(Vec<u8>),
    /// A response whose transport, and its open connection permit, is released
    /// when this object is dropped.
    Stream(Box<dyn ResponseBody>),
}

/// The authorized HTTP request with an origin-form target and Host header.
/// The body retains its instance byte charge until the transport releases it.
pub type OutboundRequest = hyper::Request<bytes::Bytes>;

/// Sends an outbound request and transfers ownership of its response body.
#[async_trait::async_trait]
pub trait HttpTransport: Send + Sync + 'static {
    /// The host supplies a single checked peer. Release the pending attempt
    /// when its headers arrive and retain the open permit with the response.
    async fn send(
        &self,
        connection: crate::wasm_sandbox::network::PinnedConnection,
        req: OutboundRequest,
    ) -> Result<OutboundResponse, FetchError>;
}
