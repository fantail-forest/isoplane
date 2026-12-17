use std::collections::BTreeMap;
use std::sync::Arc;

use isoplane_contracts::guest::imports::MAX_RUNTIME_CONFIGURATION_BYTES;

/// Validated UTF-8 JSON configuration. Values may be captured in prepared artifacts.
#[derive(Clone)]
pub struct GuestSettings(Arc<[u8]>);

/// Invalid guest configuration. Values are never included in errors.
#[derive(Debug, thiserror::Error)]
pub enum InvalidSettings {
    /// The supplied blob exceeds the host allocation limit.
    #[error(
        "runtime configuration is {actual_bytes} bytes; limit is {MAX_RUNTIME_CONFIGURATION_BYTES}"
    )]
    TooLarge { actual_bytes: usize },
    /// Configuration must be a JSON object whose values are strings.
    #[error("runtime configuration must be a JSON object of string values")]
    InvalidJson,
}

impl GuestSettings {
    /// Validates a bounded JSON object of string keys and string values.
    pub fn from_json(bytes: &[u8]) -> Result<Self, InvalidSettings> {
        if bytes.len() > MAX_RUNTIME_CONFIGURATION_BYTES {
            return Err(InvalidSettings::TooLarge {
                actual_bytes: bytes.len(),
            });
        }
        serde_json::from_slice::<BTreeMap<String, String>>(bytes)
            .map_err(|_| InvalidSettings::InvalidJson)?;
        Ok(Self(Arc::from(bytes)))
    }

    /// Writes the validated JSON to an explicitly selected private transport.
    pub fn write_json(&self, writer: &mut impl std::io::Write) -> std::io::Result<()> {
        writer.write_all(&self.0)
    }

    pub fn fill(&self, out: &mut [u8]) -> i64 {
        let copied = out.len().min(self.0.len());
        out[..copied].copy_from_slice(&self.0[..copied]);
        self.0.len() as i64
    }
}

impl Default for GuestSettings {
    fn default() -> Self {
        Self(Arc::from(&b"{}"[..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_requires_a_bounded_string_map() {
        for invalid in [
            b"[]".as_slice(),
            b"null",
            b"{\"secret\":42}",
            b"{\"secret\":\"sensitive",
        ] {
            assert!(
                matches!(
                    GuestSettings::from_json(invalid),
                    Err(InvalidSettings::InvalidJson)
                ),
                "non-string maps must be refused without echoing values"
            );
        }
        let oversized = vec![b' '; MAX_RUNTIME_CONFIGURATION_BYTES + 1];
        assert!(
            matches!(
                GuestSettings::from_json(&oversized),
                Err(InvalidSettings::TooLarge { .. })
            ),
            "configuration allocation must be bounded before parsing"
        );
        let mut maximum = b"{}".to_vec();
        maximum.resize(MAX_RUNTIME_CONFIGURATION_BYTES, b' ');
        assert!(
            GuestSettings::from_json(&maximum).is_ok(),
            "the documented maximum must be accepted"
        );
    }

    #[test]
    fn configuration_returns_full_length_for_probes_and_partial_copies() {
        let bytes = br#"{"ConnectionStrings:Db":"secret"}"#;
        let config = GuestSettings::from_json(bytes).expect("valid configuration");
        assert_eq!(
            config.fill(&mut []),
            bytes.len() as i64,
            "a probe must return the required capacity"
        );
        let mut out = [0; 3];
        assert_eq!(
            config.fill(&mut out),
            bytes.len() as i64,
            "a short buffer must still report the full length"
        );
        assert_eq!(&out, &bytes[..3], "only the available prefix may be copied");
    }
}
