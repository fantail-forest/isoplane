#[cfg(feature = "test-util")]
const _: () = assert!(
    option_env!("ISOPLANE_RELEASE_ARTIFACT").is_none(),
    "isoplane-host/test-util cannot be shipped in a release artifact"
);

#[cfg(feature = "local-debug")]
const _: () = if let Some(artifact) = option_env!("ISOPLANE_RELEASE_ARTIFACT") {
    assert!(
        !matches!(artifact.as_bytes(), b"isoplaned"),
        "isoplane-host/local-debug cannot be shipped in isoplaned"
    );
};

pub mod activator;
mod admission;
mod background;
pub mod bindings;
pub mod breaker;
pub mod cell;
#[cfg(feature = "local-debug")]
pub mod debug;
pub mod dispatcher;
pub mod disposition;
pub mod egress;
pub mod entropy;
// Unit-test doubles implement this compilation's host types, including its controlled clock.
#[cfg(test)]
extern crate self as isoplane_host;
#[cfg(test)]
#[path = "../../isoplane-harness/src/fakes.rs"]
pub mod fakes;
#[cfg(feature = "rust-guests")]
pub mod fetcher;
pub mod futures;
pub mod memory_pressure;
pub mod meters;
pub mod metrics;
mod occupancy_clock;
pub mod pool;
pub mod reactor_accounting;
pub mod response;
mod response_transport;
mod sharded_map;
pub mod slot;
#[cfg(test)]
mod test_events;
pub mod threads;
pub use activator::{EngineActivator, ReloadedTemplateDiffers, TemplateReload};
pub use bindings::{CellBindings, InstanceCtx};
pub use breaker::HangBreaker;
pub use cell::{Cell, CellConfig, DispatchResult, Services, Target};
pub use disposition::Disposition;
pub use egress::{DenyReason, HostEgressPolicy, Resolver};
#[cfg(feature = "rust-guests")]
pub use fetcher::PinnedHttpFetcher;
pub use futures::{FutureTable, PendingCapError};
pub use meters::Meters;
pub use metrics::MetricsSnapshot;
pub use pool::Activator;
pub use slot::{CallGuard, LifecycleTier};

pub type Result<T> = anyhow::Result<T>;

pub use isoplane_contracts::identity::{InstanceId, Revision};

/// Coarse wall clock in milliseconds. Guests never see it; they get the frozen
/// slice clock, so no timer is constructible in-guest.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Native monotonic nanoseconds, with no per-process origin subtracted.
/// `None` is a failed read; every
/// consumer subtracts on unsigned times, so a read flattened to zero would
/// produce a duration near 2^64 rather than a missing one.
pub fn mono_ns() -> Option<u64> {
    meters::try_read_mono_ns()
}

/// Maximum simultaneous request dispatches sharing one instance.
pub(crate) const DEFAULT_REQUESTS_PER_INSTANCE: std::num::NonZeroU16 =
    std::num::NonZeroU16::new(8).expect("8 is positive");
