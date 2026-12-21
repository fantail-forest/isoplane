//! The application's own log lines. Each becomes one record on this module's
//! tracing target and nothing else is emitted here, so a subscriber can tell
//! the application's lines from the host's by target alone.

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
        if !dispatch.admit_log(
            payload.len(),
            platform.resource_limits().log_bytes_per_dispatch,
        ) {
            return 0;
        }
        let fields = String::from_utf8_lossy(payload).to_string();
        tracing::info!(
            target: GUEST_LOG_TARGET,
            tenant = %platform.tenant(),
            app = %platform.revision().app,
            version = %platform.revision().version,
            at_ms = platform.slice_clock_ms(),
            module = %platform.revision(),
            instance = %platform.instance(),
            dispatch = dispatch.id().number(),
            level,
            %fields,
            "guest log"
        );

        0
    }
}
