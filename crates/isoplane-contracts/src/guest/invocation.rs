use serde::{Deserialize, Serialize};

/// One unit of work handed to a guest via `isoplane_handle`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchRecord<Id = u64, Cancel = u64> {
    pub dispatch_id: Id,
    pub kind: DispatchKind,
    /// The future the host completes to cancel this dispatch. A guest observes
    /// it at its next await; one that never awaits is killed at its occupancy budget.
    pub cancel_future: Cancel,
    pub occupancy_budget_ms: u32,
    /// The most host operations this dispatch may have pending at once. The
    /// host refuses the operation that would exceed it, so a guest runtime
    /// queues its own operations against this value and starts each as an
    /// earlier one completes.
    pub pending_futures_limit: u32,
    /// Wall clock at dispatch start, frozen for the slice.
    pub now_ms: u64,
}

/// The host carries typed labels all the way to the guest encoder.
/// The SDK and protocol generators see the same u64 fields as before.
#[cfg(feature = "host")]
pub type GuestDispatch = DispatchRecord<crate::identity::DispatchId, crate::identity::OperationId>;

/// What a dispatch delivers to a guest.
#[derive(Debug, Clone, Serialize, Deserialize, strum::EnumMessage, strum::IntoStaticStr)]
pub enum DispatchKind {
    /// An inbound HTTP request. The only trigger a Handler receives.
    Http(HttpRequest),
    /// Instance work consuming its background allowance, separate from HTTP requests.
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

/// Maximum number of header pairs a guest may supply for one HTTP message.
pub const MAX_GUEST_HEADERS: usize = 128;

/// Maximum combined length of guest-supplied HTTP header names and values.
pub const MAX_GUEST_HEADER_BYTES: usize = 64 << 10;

/// The response head a guest hands back via `resp_new`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    #[serde(with = "serde_bytes")]
    pub body: Vec<u8>,
    /// The guest produces chunks through `resp_write` until `resp_finish`.
    /// Returning `done` with an unfinished stream keeps that dispatch active.
    pub streaming: bool,
}

impl DispatchKind {
    pub fn label(&self) -> &'static str {
        match self {
            DispatchKind::Http(_) => "http",
            DispatchKind::Background => "background",
        }
    }
}

/// Never a valid future id: returned when allocation is refused, so a guest
/// that ignores the failure gets no wake rather than someone else's.
pub const INVALID_FUTURE: u64 = 0;

/// The execution identity for instance work, independent of every request.
pub const INSTANCE_WORK: u64 = u64::MAX;
