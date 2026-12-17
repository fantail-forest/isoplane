//! The optional Rust guest fetch capability. The transport never owns
//! the guest handle or the operation completion.

use super::api::{HttpTransport, OutboundBody, OutboundRequest, OutboundResponse, ResponseBody};
mod client;
pub use client::PlainHttp;
mod requests;
pub(super) use requests::OutboundHttp;

mod destination;
