use crate::execution_engine::*;

impl ExecutionEngine {
    /// Reclaims memory under pressure and periodically warms live templates.
    pub(in crate::execution_engine) fn sweep_idle(self: &Arc<Self>) {
        self.sweep_handler_pressure();
        self.warm_templates_in_use();
    }

    /// Re-warms the templates of modules with resident instances, every
    /// [`TEMPLATE_WARM_INTERVAL_MS`], since memory pressure can evict them
    /// from the page cache between activations. A module with no instances
    /// is left to the kernel: keeping every template resident would cost the
    /// memory density scaling to zero is for.
    fn warm_templates_in_use(&self) {
        let now_ms = crate::execution_engine::now_ms();
        let last_ms = self.templates_warmed_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last_ms) < TEMPLATE_WARM_INTERVAL_MS {
            return;
        }
        let in_use: std::collections::HashSet<_> = self
            .instances
            .residents
            .lock()
            .values()
            .map(|r| r.registration.authority.id())
            .collect();
        if in_use.is_empty() {
            return;
        }
        self.templates_warmed_ms.store(now_ms, Ordering::Relaxed);
        let entries: Vec<_> = self
            .lifecycle
            .modules
            .read()
            .values()
            .filter(|entry| in_use.contains(&entry.authority.id()))
            .cloned()
            .collect();
        for entry in entries {
            if let Err(error) = entry.lease.image.warm_page_cache() {
                tracing::warn!(cell = %self.cfg.name, module = %entry.lease.image.module(), %error,
                    "could not warm the template's page cache");
            }
        }
    }
}
