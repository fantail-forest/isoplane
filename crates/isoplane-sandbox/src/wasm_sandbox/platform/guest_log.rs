//! The application's own log lines. Each becomes one record on this module's
//! tracing target and nothing else is emitted here, so a subscriber can tell
//! the application's lines from the host's by target alone.

use std::sync::atomic::Ordering;

use super::ServingPlatform;

/// The tracing target of the record each guest log line becomes.
pub const GUEST_LOG_TARGET: &str = module_path!();

impl ServingPlatform {
    /// Log occupancy is already on the dispatch's meter; the byte cap bounds
    /// volume.
    pub(super) fn log_emit(&self, payload: &[u8], scalars: [u64; 3]) -> i64 {
        let platform = &self.platform;
        let dispatch = platform.current();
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
            .log_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_add(n))
            })
            .expect("the update closure always returns Some");
        if previous
            .checked_add(n)
            .is_none_or(|used| used > platform.guest_resources.log_bytes_per_dispatch)
        {
            return 0;
        }
        let fields = String::from_utf8_lossy(payload).to_string();
        tracing::info!(
            target: GUEST_LOG_TARGET,
            tenant = %platform.tenant,
            app = %platform.module.app,
            version = %platform.module.version,
            at_ms = platform.slice_clock_ms(),
            module = %platform.module,
            instance = %platform.instance,
            dispatch = dispatch.id().number(),
            level,
            %fields,
            "guest log"
        );

        0
    }
}
