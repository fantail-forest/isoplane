//! Transport adapters for application invocations.
#![forbid(unsafe_code)]

mod application_router;
pub mod http_server;
mod metrics;

pub use http_server::{AdmissionLimits, HTTPServer};
pub use metrics::{IngressMetrics, IngressSnapshot, LatencySnapshot};
