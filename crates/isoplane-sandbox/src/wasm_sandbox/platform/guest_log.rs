//! The application's own log lines. Each becomes one record on this module's
//! tracing target and nothing else is emitted here, so a subscriber can tell
//! the application's lines from the host's by target alone.

use std::sync::atomic::Ordering;

use super::ServingPlatform;
use crate::wasm_sandbox::api::{ExecutionControl, InvocationControl};

/// The tracing target of the record each guest log line becomes.
pub const GUEST_LOG_TARGET: &str = module_path!();

impl<E: ExecutionControl> ServingPlatform<E> {
    /// Log occupancy is already on the dispatch's meter; the byte cap bounds
    /// volume.
    pub(super) fn log_emit(&self, payload: &[u8], scalars: [u64; 3]) -> i64 {
        let execution = self.execution();
        let dispatch = execution.current();
        // A severity the host does not know is still a log line, never a trap.
        let level = match u8::try_from(scalars[0]) {
            Ok(level @ 0..=4) => level,
            _ => {
                self.log_level_unknown(scalars[0]);
                4
            }
        };
        let n = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let previous = dispatch
            .scope()
            .log_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_add(n))
            })
            .expect("the update closure always returns Some");
        if previous
            .checked_add(n)
            .is_none_or(|used| used > execution.platform().guest_resources.log_bytes_per_dispatch)
        {
            return 0;
        }
        let fields = String::from_utf8_lossy(payload).to_string();
        tracing::info!(
            target: GUEST_LOG_TARGET,
            tenant = %execution.platform().tenant,
            app = %execution.platform().module.app,
            version = %execution.platform().module.version,
            at_ms = execution.platform().slice_clock_ms(),
            module = %execution.platform().module,
            instance = %execution.platform().instance,
            dispatch = dispatch.id(),
            level,
            %fields,
            "guest log"
        );

        0
    }
}
