/// Maximum simultaneously retained native handles for an instance.
#[derive(Debug, Clone, Copy)]
pub struct ResourceCount(pub usize);

/// Bounds the host records retained on behalf of one instance.
pub struct ResourceLimits {
    pub handles: ResourceCount,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            handles: ResourceCount(GuestResourceLimits::default().native_handles),
        }
    }
}

/// Host-side budgets for each guest instance. Zero denies the corresponding resource.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestResourceLimits {
    /// Simultaneously retained native handles, address grants and outbound bodies.
    pub native_handles: usize,
    /// Maximum incoming guest log payload bytes accepted per dispatch.
    pub log_bytes_per_dispatch: u32,
    /// Maximum guest trace spans retained in one instance.
    #[cfg(feature = "rust-guests")]
    pub trace_spans: usize,
    /// Maximum UTF-8 name bytes retained by the instance's guest trace spans.
    #[cfg(feature = "rust-guests")]
    pub trace_name_bytes: usize,
    /// Maximum responses retained in one instance.
    pub response_handles: usize,
}

impl Default for GuestResourceLimits {
    fn default() -> Self {
        Self {
            native_handles: 1024,
            log_bytes_per_dispatch: 256 * 1024,
            #[cfg(feature = "rust-guests")]
            trace_spans: 1024,
            #[cfg(feature = "rust-guests")]
            trace_name_bytes: 256 * 1024,
            response_handles: 1024,
        }
    }
}
