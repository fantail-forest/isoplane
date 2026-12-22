#[cfg(unix)]
use isoplane_contracts::lifecycle::PublicationCondition;
use isoplane_contracts::{
    config::AppManifest,
    identity::{DeploymentId, Revision, SettingsEpoch},
    lifecycle::{SettingsDigest, TemplateReference, TemplateScope},
};
#[cfg(unix)]
use isoplane_providers::application_secret_source::SettingsError;

/// An opaque directory name beneath this node's prepared-artifact registry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct ArtifactLocator(String);

impl ArtifactLocator {
    pub(super) const PREFIX: &str = "artifact-";

    #[cfg(unix)]
    pub(in crate::artifacts) fn from_path(path: &std::path::Path) -> Option<Self> {
        path.file_name()?.to_str()?.to_owned().try_into().ok()
    }

    /// A checked single directory component, independent of storage roots.
    #[cfg(unix)]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ArtifactLocator {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !value
            .strip_prefix(Self::PREFIX)
            .is_some_and(|tail| !tail.is_empty())
            || value.len() > 128
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err("expected a single artifact directory name");
        }
        Ok(Self(value))
    }
}

impl From<ArtifactLocator> for String {
    fn from(value: ArtifactLocator) -> Self {
        value.0
    }
}

/// A complete publication. Only this form can be sent through the control channel.
pub type DeploymentReceipt = Receipt<[u8; 32]>;

/// The writer binds the settings digest before releasing the publication.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt<Seal> {
    pub(super) inputs: StoredInputs,
    /// Immutable deployment version.
    pub(super) version: DeploymentId,
    /// Node-local artifact identity; never an arbitrary filesystem path.
    pub(super) artifact_key: ArtifactLocator,
    /// SHA256 of the complete prepared manifest.
    #[serde(with = "hex::serde")]
    pub(super) manifest_sha256: [u8; 32],
    /// Content digest of the owner-bound private settings snapshot alongside the artifact.
    #[serde(with = "hex::serde", bound(serialize = "Seal: AsRef<[u8]>"))]
    pub(super) settings_digest: Seal,
    /// Exact trusted producer provenance.
    pub(super) runtime_profile: isoplane_contracts::identity::RuntimeVersion,
    /// Runtime policy and application registration data.
    pub(super) manifest: AppManifest,
}

/// Both generations of selection identify the application and its backing.
/// Only a receipt with the preparation inputs can authorize a restore.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecordedReceipt {
    #[serde(default, deserialize_with = "read_inputs")]
    inputs: Option<StoredInputs>,
    version: DeploymentId,
    artifact_key: ArtifactLocator,
    #[serde(with = "hex::serde")]
    manifest_sha256: [u8; 32],
    #[serde(with = "hex::serde")]
    settings_digest: [u8; 32],
    runtime_profile: isoplane_contracts::identity::RuntimeVersion,
    manifest: AppManifest,
}

// The original format omits this field. A present value must be complete.
fn read_inputs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<StoredInputs>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}

impl RecordedReceipt {
    #[cfg(unix)]
    pub(crate) fn revision(&self) -> Revision {
        Revision::new(&self.manifest.name, self.version.clone())
    }

    #[cfg(unix)]
    pub(crate) fn locator(&self) -> &ArtifactLocator {
        &self.artifact_key
    }

    pub(crate) fn complete(self) -> Option<DeploymentReceipt> {
        Some(DeploymentReceipt {
            inputs: self.inputs?,
            version: self.version,
            artifact_key: self.artifact_key,
            manifest_sha256: self.manifest_sha256,
            settings_digest: self.settings_digest,
            runtime_profile: self.runtime_profile,
            manifest: self.manifest,
        })
    }
}

impl<'de> serde::Deserialize<'de> for DeploymentReceipt {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        RecordedReceipt::deserialize(d)?
            .complete()
            .ok_or_else(|| serde::de::Error::missing_field("inputs"))
    }
}

/// The protected envelope authenticates these hashes and their exact
/// locator. In particular the base digest cannot be inferred from a path.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredInputs {
    bundle: [u8; 32],
    initialization: [u8; 32],
    epoch: SettingsEpoch,
    record_version: u64,
    pub(super) baseline: Option<StoredBase>,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Hash)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::artifacts) struct StoredBase {
    pub(in crate::artifacts) key: [u8; 32],
    pub(in crate::artifacts) release: Option<isoplane_contracts::identity::BaselineId>,
    pub(in crate::artifacts) digest: [u8; 32],
    pub(in crate::artifacts) image: [u8; 32],
}

#[cfg(unix)]
impl StoredBase {
    pub(in crate::artifacts) fn local_name(key: &[u8; 32]) -> String {
        format!("baseline-{}", hex::encode(key))
    }

    pub(in crate::artifacts) fn release_name(key: &[u8; 32]) -> String {
        format!("release-{}", hex::encode(key))
    }

    pub(in crate::artifacts) fn name(&self) -> String {
        match self.release {
            Some(_) => Self::release_name(&self.key),
            None => Self::local_name(&self.key),
        }
    }
}

impl std::fmt::Debug for StoredInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoredInputs(..)")
    }
}

#[cfg(unix)]
impl StoredInputs {
    pub(super) fn bind(
        expected: &PublicationCondition,
        baseline: Option<StoredBase>,
    ) -> Result<Self, crate::artifacts::ArtifactError> {
        if expected.baseline != baseline.as_ref().map(|base| base.image)
            || expected.runtime.shared_runtime_sdk_version().is_some() != baseline.is_some()
        {
            return Err(crate::artifacts::ArtifactError::Corrupt);
        }
        Ok(Self {
            bundle: expected.bundle,
            initialization: expected.initialization,
            epoch: expected.settings,
            record_version: expected.record_version,
            baseline,
        })
    }

    #[cfg(test)]
    fn fixture(epoch: SettingsEpoch) -> Self {
        Self {
            bundle: [0; 32],
            initialization: [1; 32],
            epoch,
            record_version: 1,
            baseline: Some(StoredBase {
                key: [2; 32],
                release: None,
                digest: [3; 32],
                image: [4; 32],
            }),
        }
    }
}

/// The part of a receipt that a protected settings envelope must match.
#[cfg(unix)]
pub(crate) struct SettingsBinding {
    pub(crate) epoch: SettingsEpoch,
    pub(crate) manifest_sha256: [u8; 32],
    pub(crate) policy: [u8; 32],
}

impl<Seal> Receipt<Seal> {
    /// Preserve the stored policy digest across staging and readback.
    #[cfg(unix)]
    pub(crate) fn settings_binding(&self) -> Result<SettingsBinding, SettingsError> {
        let encoded = serde_json::to_vec(&(
            &self.manifest,
            &self.runtime_profile,
            &self.artifact_key,
            &self.inputs,
        ))
        .map_err(|_| SettingsError::Malformed)?;
        Ok(SettingsBinding {
            epoch: self.inputs.epoch,
            manifest_sha256: self.manifest_sha256,
            policy: *blake3::hash(&encoded).as_bytes(),
        })
    }

    #[cfg(unix)]
    pub(crate) fn locator(&self) -> &ArtifactLocator {
        &self.artifact_key
    }

    #[cfg(unix)]
    pub(crate) fn condition(&self) -> PublicationCondition {
        PublicationCondition {
            revision: self.revision(),
            runtime: self.runtime_profile.clone(),
            bundle: self.inputs.bundle,
            initialization: self.inputs.initialization,
            settings: self.inputs.epoch,
            record_version: self.inputs.record_version,
            baseline: self.inputs.baseline.as_ref().map(|base| base.image),
        }
    }

    /// Identify the exact application deployment independently of the selected version.
    pub fn revision(&self) -> Revision {
        Revision::new(&self.manifest.name, self.version.clone())
    }
}

// The staging writer cannot serialize, select, or load this receipt. Only the
// settings writer fills in the digest, under the matching publication lease.
#[cfg(unix)]
pub(crate) type StagedReceipt = Receipt<Option<SettingsDigest>>;

#[cfg(unix)]
impl StagedReceipt {
    pub(crate) fn finish(
        self,
        digest: SettingsDigest,
    ) -> Result<DeploymentReceipt, crate::artifacts::ArtifactError> {
        if self.settings_digest != Some(digest) {
            return Err(crate::artifacts::ArtifactError::Conflict);
        }
        Ok(DeploymentReceipt {
            inputs: self.inputs,
            version: self.version,
            artifact_key: self.artifact_key,
            manifest_sha256: self.manifest_sha256,
            settings_digest: digest.0,
            runtime_profile: self.runtime_profile,
            manifest: self.manifest,
        })
    }
}

impl DeploymentReceipt {
    #[cfg(unix)]
    pub(in crate::artifacts) fn runtime(&self) -> &isoplane_contracts::identity::RuntimeVersion {
        &self.runtime_profile
    }

    #[cfg(unix)]
    pub(in crate::artifacts) fn baseline(&self) -> Option<&StoredBase> {
        self.inputs.baseline.as_ref()
    }

    /// Application policy carried by the exact prepared revision.
    pub fn policy(&self) -> &AppManifest {
        &self.manifest
    }

    /// Project the sealed identity. The loader verifies both digests against the files.
    pub fn template(&self) -> TemplateReference {
        TemplateReference {
            revision: self.revision(),
            runtime: self.runtime_profile.clone(),
            scope: TemplateScope::Installation,
            manifest_sha256: self.manifest_sha256,
            settings: SettingsDigest(self.settings_digest),
        }
    }
}

#[cfg(all(unix, test))]
mod fixtures;

#[cfg(test)]
mod receipt_tests {
    use super::ArtifactLocator;

    #[test]
    fn artifact_keys_cannot_escape_the_node_owned_registry() {
        for key in [
            "",
            ".",
            "..",
            "../artifact",
            "/etc/passwd",
            "baseline-anything",
            "artifact-",
            "a/b",
            "a\\b",
            "a.b",
        ] {
            assert!(
                ArtifactLocator::try_from(key.to_owned()).is_err(),
                "catalog artifact key must not name arbitrary paths: {key}"
            );
        }
        assert!(
            ArtifactLocator::try_from("x".repeat(129)).is_err(),
            "artifact key length must be bounded"
        );
        assert!(
            ArtifactLocator::try_from("artifact-abc_123".to_owned()).is_ok(),
            "generated opaque artifact names must be accepted"
        );
    }
}
