//! The operator controls both the runtime inventory and signing pin.
//! Application archives cannot supply either.
use super::FieldViolation;
use isoplane_providers::artifact_manager::ReleasePin;

/// A required installed release. Missing or invalid output fails both
/// deployment and restart without consulting the local compiler.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRelease {
    /// Immutable installation-wide release name.
    pub name: String,
    /// Exact SDK version listed in the verified local inventory.
    pub sdk_version: String,
    /// Pinned Ed25519 verification key as 64 hexadecimal digits.
    pub public_key: String,
}

impl RuntimeRelease {
    fn decode(&self) -> Result<ReleasePin, &'static str> {
        semver::Version::parse(&self.sdk_version)
            .map_err(|_| "runtime_release requires an exact SDK version")?;
        let mut key = [0u8; 32];
        hex::decode_to_slice(&self.public_key, &mut key)
            .map_err(|_| "runtime_release.public_key requires 64 hexadecimal digits")?;
        ReleasePin::new(&self.name, key).map_err(|_| "runtime_release name or key is invalid")
    }
}

/// Preserve the operator's spelling for print mode. Defer any validation
/// error until the owning application is reached in declaration order.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(from = "RuntimeRelease")]
pub struct ConfiguredRelease {
    #[serde(flatten)]
    input: RuntimeRelease,
    #[serde(skip)]
    pin: Result<ReleasePin, &'static str>,
}

impl From<RuntimeRelease> for ConfiguredRelease {
    fn from(input: RuntimeRelease) -> Self {
        Self {
            pin: input.decode(),
            input,
        }
    }
}

impl ConfiguredRelease {
    pub(crate) fn sdk(&self) -> &str {
        &self.input.sdk_version
    }

    pub(crate) fn approval(&self) -> Result<&ReleasePin, FieldViolation> {
        self.pin
            .as_ref()
            .map_err(|reason| FieldViolation::Preparation((*reason).into()))
    }
}
