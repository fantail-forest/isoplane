use isoplane_contracts::config::AppManifest;
use isoplane_contracts::identity::Revision;
use isoplane_contracts::lifecycle::{SettingsDigest, TemplateReference, TemplateScope};

/// An opaque directory name beneath this node's prepared-artifact registry.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ArtifactLocator(String);

impl TryFrom<String> for ArtifactLocator {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err("artifact key must contain only letters, digits, hyphens or underscores");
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
    /// Immutable deployment version.
    pub version: String,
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

impl DeploymentReceipt {
    pub fn revision(&self) -> Revision {
        Revision::new(&self.manifest.name, &self.version)
    }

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
