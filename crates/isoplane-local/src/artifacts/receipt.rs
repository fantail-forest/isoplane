#[cfg(unix)]
use isoplane_contracts::lifecycle::PublicationCondition;
use isoplane_contracts::{
    config::AppManifest,
    identity::{DeploymentId, Revision, SettingsEpoch},
    lifecycle::{SettingsDigest, TemplateReference, TemplateScope},
};

/// An opaque directory name beneath this node's prepared-artifact registry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ArtifactLocator(String);

impl TryFrom<String> for ArtifactLocator {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !value
            .strip_prefix("artifact-")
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

/// Immutable local preparation output selected for an application.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeploymentReceipt {
    pub(crate) inputs: StoredInputs,
    /// Immutable deployment version.
    pub version: DeploymentId,
    /// Node-local artifact identity; never an arbitrary filesystem path.
    pub artifact_key: ArtifactLocator,
    /// SHA256 of the complete prepared manifest.
    pub manifest_sha256: String,
    /// Content digest of the owner-bound private settings snapshot alongside the artifact.
    pub settings_digest: String,
    /// Exact trusted producer provenance.
    pub runtime_profile: isoplane_contracts::identity::RuntimeVersion,
    /// Runtime policy and application registration data.
    pub manifest: AppManifest,
}

impl ArtifactLocator {
    /// A checked single directory component, independent of storage roots.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The protected envelope authenticates these hashes and their exact
/// locator. In particular the base digest cannot be inferred from a path.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredInputs {
    bundle: [u8; 32],
    initialization: [u8; 32],
    epoch: SettingsEpoch,
    record_version: u64,
    pub(super) baseline: Option<StoredBase>,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Hash)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredBase {
    pub(super) key: [u8; 32],
    pub(super) release: Option<isoplane_contracts::identity::BaselineId>,
    pub(super) digest: [u8; 32],
    pub(super) image: [u8; 32],
}

#[cfg(unix)]
impl StoredBase {
    pub(super) fn name(&self) -> String {
        let kind = if self.release.is_some() {
            "release"
        } else {
            "baseline"
        };
        format!("{kind}-{}", hex::encode(self.key))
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
    ) -> Result<Self, ReceiptError> {
        if expected.baseline != baseline.as_ref().map(|base| base.image)
            || expected.runtime.shared_runtime_sdk_version().is_some() != baseline.is_some()
        {
            return Err(ReceiptError);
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
    pub(crate) fn fixture(epoch: SettingsEpoch) -> Self {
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

impl DeploymentReceipt {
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

    /// Decode the installed reference. The loader still has to verify its digests against
    /// the stored files.
    pub fn template(&self) -> Result<TemplateReference, ReceiptError> {
        fn digest(s: &str) -> Result<[u8; 32], ReceiptError> {
            let mut d = [0; 32];
            hex::decode_to_slice(s, &mut d).map_err(|_| ReceiptError)?;
            Ok(d)
        }
        Ok(TemplateReference {
            revision: self.revision(),
            runtime: self.runtime_profile.clone(),
            scope: TemplateScope::Installation,
            manifest_sha256: digest(&self.manifest_sha256)?,
            settings: SettingsDigest(digest(&self.settings_digest)?),
        })
    }
}

/// Either the prepared image digest or the settings digest is malformed.
#[derive(Debug, thiserror::Error)]
#[error("invalid prepared manifest or settings digest")]
pub struct ReceiptError;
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
