//! One immutable policy binds all configuration and endpoint permissions
//! to one owner, revision and template. A host grant has no snapshot API.
use super::{Revision, SettingsEpoch};
use crate::{
    guest::imports::MAX_RUNTIME_CONFIGURATION_BYTES,
    lifecycle::{TemplateReference, TemplateScope},
};
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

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
    fn check_size(actual_bytes: usize) -> Result<(), InvalidSettings> {
        if actual_bytes > MAX_RUNTIME_CONFIGURATION_BYTES {
            return Err(InvalidSettings::TooLarge { actual_bytes });
        }
        Ok(())
    }

    /// Encode the effective project settings in key order. The same byte
    /// limit applies to escaped JSON here and to a file supplied to a host.
    pub fn from_values(values: &BTreeMap<String, String>) -> Result<Self, InvalidSettings> {
        let bytes = serde_json::to_vec(values).map_err(|_| InvalidSettings::InvalidJson)?;
        Self::check_size(bytes.len())?;
        Ok(Self(bytes.into()))
    }

    /// Validates a bounded JSON object of string keys and string values.
    pub fn from_json(bytes: &[u8]) -> Result<Self, InvalidSettings> {
        Self::check_size(bytes.len())?;
        serde_json::from_slice::<BTreeMap<String, String>>(bytes)
            .map_err(|_| InvalidSettings::InvalidJson)?;
        Ok(Self(Arc::from(bytes)))
    }

    /// Writes the validated JSON to an explicitly selected private transport.
    pub fn write_json(&self, writer: &mut impl std::io::Write) -> std::io::Result<()> {
        writer.write_all(&self.0)
    }

    /// Copy up to the guest-provided capacity and report the full size.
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

/// A complete immutable settings capture. No public fields can be mixed
/// across revisions, and only the guest bytes can reach guest imports.
#[derive(Clone)]
pub struct SettingsSnapshot {
    owner: Arc<str>,
    revision: Revision,
    configuration: GuestSettings,
    endpoints: Arc<[SocketAddr]>,
    epoch: SettingsEpoch,
}

/// Only exact individual destinations can supplement the default policy.
pub fn valid_destination(address: &SocketAddr) -> bool {
    let ip = address.ip().to_canonical();
    address.port() != 0 && !ip.is_unspecified() && !ip.is_multicast()
}

impl SettingsSnapshot {
    /// Bind a complete, bounded settings map and endpoint set to one owner.
    pub fn freeze(
        owner: &str,
        revision: Revision,
        configuration: GuestSettings,
        mut endpoints: Vec<SocketAddr>,
    ) -> Result<Self, SettingsError> {
        if owner.trim().is_empty()
            || revision.app.trim().is_empty()
            || revision.version.as_str().trim().is_empty()
        {
            return Err(SettingsError::Denied);
        }
        if !endpoints.iter().all(valid_destination) {
            return Err(SettingsError::Malformed);
        }
        endpoints.sort_unstable();
        endpoints.dedup();
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.settings.v1\0");
        for bytes in [
            owner.as_bytes(),
            revision.app.as_bytes(),
            revision.version.as_str().as_bytes(),
            configuration.0.as_ref(),
        ] {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        for address in &endpoints {
            let encoded = address.to_string();
            hash.update(&(encoded.len() as u64).to_le_bytes());
            hash.update(encoded.as_bytes());
        }
        let epoch = SettingsEpoch(*hash.finalize().as_bytes());
        Ok(Self {
            owner: Arc::from(owner),
            revision,
            configuration,
            endpoints: endpoints.into(),
            epoch,
        })
    }

    /// Identity covering both guest and host policy.
    pub fn epoch(&self) -> SettingsEpoch {
        self.epoch
    }
    /// The sole deployment allowed to consume this snapshot.
    pub fn revision(&self) -> &Revision {
        &self.revision
    }
    /// The validated input for this preparation attempt.
    pub fn configuration(&self) -> &GuestSettings {
        &self.configuration
    }
    /// The normalized host-only destination exceptions.
    pub fn destinations(&self) -> &[SocketAddr] {
        &self.endpoints
    }

    /// Verify the established owner before resolving a revision. A host
    /// never applies a snapshot to a sibling or a subsequent deployment.
    pub fn authorize(&self, owner: &str, revision: &Revision) -> Result<HostGrant, SettingsError> {
        self.check(owner, revision)?;
        Ok(HostGrant {
            snapshot: self.clone(),
            installed: None,
        })
    }

    /// A provider may issue an installed grant only after reading and verifying
    /// the protected settings receipt for this exact template.
    pub fn authorize_installed(
        &self,
        owner: &str,
        reference: &TemplateReference,
    ) -> Result<HostGrant, SettingsError> {
        self.check(owner, &reference.revision)?;
        if reference.scope != TemplateScope::Installation {
            return Err(SettingsError::Denied);
        }
        Ok(HostGrant {
            snapshot: self.clone(),
            installed: Some(Arc::new(reference.clone())),
        })
    }

    fn check(&self, owner: &str, revision: &Revision) -> Result<(), SettingsError> {
        if self.owner.as_ref() != owner || self.revision.app != revision.app {
            return Err(SettingsError::Denied);
        }
        if &self.revision != revision {
            return Err(SettingsError::WrongEpoch);
        }
        Ok(())
    }
}

/// The exact policy for activation. Retained through the last registration pin.
#[derive(Clone)]
pub struct HostGrant {
    snapshot: SettingsSnapshot,
    installed: Option<Arc<TemplateReference>>,
}

impl HostGrant {
    /// Installation and session grants cannot be interchanged. A session
    /// carries its frozen epoch directly, a deployment binds the sealed receipt.
    pub fn verify(&self, owner: &str, reference: &TemplateReference) -> Result<(), SettingsError> {
        self.check(owner, &reference.revision)?;
        match (&self.installed, reference.scope) {
            (Some(installed), TemplateScope::Installation) if installed.as_ref() == reference => {
                Ok(())
            }
            (None, TemplateScope::Session)
                if reference.settings == self.epoch().session_digest() =>
            {
                Ok(())
            }
            _ => Err(SettingsError::WrongEpoch),
        }
    }

    /// Reject use by another owner or revision.
    pub fn check(&self, owner: &str, revision: &Revision) -> Result<(), SettingsError> {
        self.snapshot.check(owner, revision)
    }
    /// Identity covering both guest and host policy.
    pub fn epoch(&self) -> SettingsEpoch {
        self.snapshot.epoch
    }
    /// Copy only the original guest JSON for runtime_config_get. The
    /// endpoint list is host policy and never enters this buffer.
    pub fn runtime_config_get(&self, out: &mut [u8]) -> i64 {
        self.snapshot.configuration.fill(out)
    }
    /// Endpoints authorized by this exact deployment for host networking.
    pub fn allowed_destinations(&self) -> &[SocketAddr] {
        &self.snapshot.endpoints
    }
    /// The normalized host-only destination exceptions.
    pub fn destinations(&self) -> Arc<[SocketAddr]> {
        self.snapshot.endpoints.clone()
    }
}

/// Provider failures never contain configuration bytes or backend credentials.
#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub enum SettingsError {
    #[error("settings access denied")]
    Denied,
    #[error("required settings are missing")]
    Missing,
    #[error("unsafe settings permissions")]
    UnsafePermissions,
    #[error("malformed application settings")]
    Malformed,
    #[error("settings do not match the revision")]
    WrongEpoch,
    #[error("settings temporarily unavailable")]
    Unavailable,
}

#[cfg(test)]
mod tests;
