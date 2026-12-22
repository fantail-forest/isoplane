use serde::{Deserialize, Serialize};
use std::{net::IpAddr, sync::Arc};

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
