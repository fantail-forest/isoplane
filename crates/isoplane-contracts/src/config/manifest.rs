use serde::{Deserialize, Serialize};
use std::{net::IpAddr, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppManifest {
    pub name: String,
    #[serde(default)]
    pub bindings: Bindings,
    /// Operator-selected soft memory ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_memory_bytes: Option<super::GuestMemoryBytes>,
    /// Operator-selected resource budgets, resolved against the defaults.
    #[serde(default)]
    pub resource_limits: super::ResourceLimitOverrides,
    /// Structural module bounds enforced before preparation.
    #[serde(default)]
    pub validation_limits: super::ValidationLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    /// Egress allowlist. `None` leaves the platform's default egress policy in force.
    #[serde(default)]
    pub fetch_allowlist: Option<HostAllowlist>,
}

/// Preserve the operator's strings for receipt equality and serialization.
/// The normalized patterns are immutable and shared by all network operations.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "Vec<String>")]
pub struct HostAllowlist(Arc<[(String, HostPattern)]>);

#[derive(Debug, PartialEq, Eq)]
enum HostPattern {
    Exact(String),
    Suffix(String),
    Address(IpAddr),
}

impl From<Vec<String>> for HostAllowlist {
    fn from(values: Vec<String>) -> Self {
        Self(
            values
                .into_iter()
                .map(|text| {
                    let name = text.trim().to_ascii_lowercase();
                    let pattern = if let Some(suffix) = name.strip_prefix("*.") {
                        HostPattern::Suffix(suffix.to_owned())
                    } else if let Ok(ip) = name.parse::<IpAddr>() {
                        HostPattern::Address(ip.to_canonical())
                    } else {
                        HostPattern::Exact(name)
                    };
                    (text, pattern)
                })
                .collect(),
        )
    }
}

impl Serialize for HostAllowlist {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|(source, _)| source))
    }
}

impl HostAllowlist {
    /// Match a normalized name or the canonical equivalent of a numeric host.
    pub fn contains_name(&self, name: &str) -> bool {
        self.matches(name, None)
    }

    /// A literal and its IPv4-mapped spelling identify the same numeric host.
    pub fn contains_address(&self, ip: IpAddr) -> bool {
        self.matches(&ip.to_string(), Some(ip.to_canonical()))
    }

    fn matches(&self, name: &str, ip: Option<IpAddr>) -> bool {
        self.0.iter().any(|(_, pattern)| match pattern {
            HostPattern::Address(expected) => Some(*expected) == ip,
            HostPattern::Exact(expected) => name == expected,
            HostPattern::Suffix(suffix) => name
                .strip_suffix(suffix.as_str())
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.')),
        })
    }
}

impl AppManifest {
    /// Resource ceilings after applying operator overrides.
    pub fn effective_limits(&self) -> super::Limits {
        let mut limits = self.resource_limits.resolve();
        limits.instance_memory_max = self.memory_max_bytes();
        limits
    }

    /// Memory ceiling after applying the independent operator override.
    pub fn memory_max_bytes(&self) -> u64 {
        self.memory_limit().get()
    }

    /// Validated soft linear-memory allowance for initialization and execution.
    pub fn memory_limit(&self) -> super::GuestMemoryBytes {
        self.guest_memory_bytes.unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::AppManifest;

    #[test]
    fn defaults_and_numeric_overrides_define_the_application_budgets() {
        let defaults: AppManifest = serde_json::from_str(r#"{"name":"app"}"#).unwrap();
        let limits = defaults.effective_limits();
        assert_eq!(limits.instance_memory_max, 512 << 20);
        assert_eq!(limits.occupancy_ms_per_dispatch, 300_000);
        assert_eq!(limits.pending_futures_per_dispatch, 4096);
        assert_eq!(limits.instance_open_connections, 32);
        assert_eq!(limits.package_bytes, 50 << 20);

        let configured: AppManifest = serde_json::from_str(
            r#"{
            "name":"bounded", "guest_memory_bytes":67108864,
            "resource_limits": {
                "occupancy_ms_per_dispatch":17,"pending_futures_per_dispatch":3,
                "instance_open_connections":4,"package_bytes":1024}
        }"#,
        )
        .unwrap();
        let limits = configured.effective_limits();
        assert_eq!(limits.instance_memory_max, 64 << 20);
        assert_eq!(limits.occupancy_ms_per_dispatch, 17);
        assert_eq!(limits.pending_futures_per_dispatch, 3);
        assert_eq!(limits.instance_open_connections, 4);
        assert_eq!(limits.package_bytes, 1024);
    }
}
