use super::*;
use crate::artifacts::StagedReceipt;
use crate::protected::{self, PrivateFileError};
use isoplane_providers::application_secret_source::GuestSettings;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const FILE: &str = "runtime-settings.json";
const MAX_BYTES: usize = 8 * isoplane_contracts::guest::imports::MAX_RUNTIME_CONFIGURATION_BYTES;

/// Only the envelope crosses the protected storage boundary. Preserve JSON
/// bytes verbatim. Neither guest reads nor debug output can expose the grant.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    tenant: String,
    application: String,
    version: isoplane_contracts::identity::DeploymentId,
    #[serde(with = "hex::serde")]
    manifest_sha256: [u8; 32],
    policy: [u8; 32],
    epoch: isoplane_contracts::identity::SettingsEpoch,
    configuration: Vec<u8>,
    allowed_destinations: Vec<std::net::SocketAddr>,
}

fn policy<S>(receipt: &DeploymentReceipt<S>) -> Result<[u8; 32], SettingsError> {
    let encoded = serde_json::to_vec(&(
        &receipt.manifest,
        &receipt.runtime_profile,
        &receipt.artifact_key,
        &receipt.inputs,
    ))
    .map_err(|_| SettingsError::Malformed)?;
    Ok(*blake3::hash(&encoded).as_bytes())
}

fn classify(error: PrivateFileError) -> SettingsError {
    match error {
        PrivateFileError::Missing(_) => SettingsError::Missing,
        PrivateFileError::Protection(_) | PrivateFileError::Unsupported => {
            SettingsError::UnsafePermissions
        }
        PrivateFileError::Changed(_) | PrivateFileError::Io { .. } => SettingsError::Unavailable,
    }
}

/// This borrow pins the publication and its exact manifest until the
/// envelope digest has been installed in the pending receipt.
pub(crate) struct SealTarget<'a> {
    owner: &'a str,
    publication: &'a crate::artifacts::ArtifactLease,
    receipt: &'a mut StagedReceipt,
}

impl<'a> SealTarget<'a> {
    pub(crate) fn new(
        owner: &'a str,
        publication: &'a crate::artifacts::ArtifactLease,
        receipt: &'a mut StagedReceipt,
    ) -> Self {
        Self {
            owner,
            publication,
            receipt,
        }
    }
}

impl SettingsCapture {
    pub(crate) fn seal(
        settings: &SettingsSnapshot,
        target: SealTarget<'_>,
    ) -> Result<SettingsDigest, SettingsError> {
        let SealTarget {
            owner,
            publication,
            receipt,
        } = target;
        settings.authorize(owner, &receipt.revision())?;
        publication.verify().map_err(classify)?;
        let directory = publication.directory();
        if settings.epoch() != receipt.condition().settings
            || receipt.settings_digest.is_some()
            || directory.file_name() != Some(std::ffi::OsStr::new(receipt.artifact_key.as_str()))
        {
            return Err(SettingsError::WrongEpoch);
        }
        let mut configuration = Vec::new();
        settings
            .configuration()
            .write_json(&mut configuration)
            .map_err(|_| SettingsError::Unavailable)?;
        let envelope = Envelope {
            tenant: owner.to_owned(),
            application: receipt.manifest.name.clone(),
            version: receipt.version.clone(),
            manifest_sha256: receipt.manifest_sha256,
            policy: policy(receipt)?,
            epoch: settings.epoch(),
            configuration,
            allowed_destinations: settings.destinations().to_vec(),
        };
        let encoded = serde_json::to_vec(&envelope).map_err(|_| SettingsError::Malformed)?;
        if encoded.len() > MAX_BYTES {
            return Err(SettingsError::Malformed);
        }
        let digest = SettingsDigest(*blake3::hash(&encoded).as_bytes());
        protected::write_new(&directory.join(FILE), &encoded).map_err(classify)?;
        publication.verify().map_err(classify)?;
        receipt.settings_digest = Some(digest);
        Ok(digest)
    }
}

pub(super) struct Installed {
    owner: String,
    reference: TemplateReference,
    epoch: isoplane_contracts::identity::SettingsEpoch,
    path: PathBuf,
    policy: [u8; 32],
}

impl Installed {
    pub(super) fn bind(
        owner: &str,
        root: &Path,
        receipt: &DeploymentReceipt,
    ) -> Result<Self, SettingsError> {
        if owner.trim().is_empty()
            || receipt.manifest.name.trim().is_empty()
            || receipt.version.as_str().trim().is_empty()
        {
            return Err(SettingsError::Denied);
        }
        Ok(Self {
            owner: owner.to_owned(),
            reference: receipt.template(),
            epoch: receipt.condition().settings,
            path: root.join(receipt.artifact_key.as_str()).join(FILE),
            policy: policy(receipt)?,
        })
    }

    /// Called by the loader on its storage worker, with the original backing pinned.
    pub(super) fn revalidate(&self) -> Result<(), SettingsError> {
        self.verify(&self.reference.revision, &self.reference)
            .map(drop)
    }

    pub(super) fn verify(
        &self,
        revision: &Revision,
        receipt: &TemplateReference,
    ) -> Result<HostGrant, SettingsError> {
        if self.reference.revision.app != revision.app {
            return Err(SettingsError::Denied);
        }
        if &self.reference != receipt || &receipt.revision != revision {
            return Err(SettingsError::WrongEpoch);
        }
        let encoded = protected::read(&self.path, MAX_BYTES + 1).map_err(classify)?;
        if encoded.len() > MAX_BYTES {
            return Err(SettingsError::Malformed);
        }
        let envelope: Envelope =
            serde_json::from_slice(&encoded).map_err(|_| SettingsError::Malformed)?;
        let configuration = GuestSettings::from_json(&envelope.configuration)
            .map_err(|_| SettingsError::Malformed)?;
        if envelope.tenant != self.owner || envelope.application != revision.app {
            return Err(SettingsError::Denied);
        }
        if blake3::hash(&encoded).as_bytes() != &receipt.settings.0
            || envelope.version != revision.version
            || envelope.policy != self.policy
            || envelope.manifest_sha256 != receipt.manifest_sha256
        {
            return Err(SettingsError::WrongEpoch);
        }
        let snapshot = SettingsSnapshot::freeze(
            &self.owner,
            revision.clone(),
            configuration,
            envelope.allowed_destinations,
        )?;
        if snapshot.epoch() != envelope.epoch || envelope.epoch != self.epoch {
            return Err(SettingsError::WrongEpoch);
        }
        snapshot.authorize_installed(&self.owner, receipt)
    }
}

#[cfg(test)]
mod tests;
