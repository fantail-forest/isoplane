//! One SDK identity for package admission, inventory and cache administration.
/// The production runtime module the SDK carries, as its `runtime.json` names it.
pub const RUNTIME_MODULE: &str = "Isoplane.MonoRuntime.wasm";

/// The runtime ABI and compatibility requirement embedded by an SDK.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkRuntime {
    /// The SDK release that carries the runtime.
    sdk_version: String,
    /// Runtime contract implemented by the module.
    runtime_contract: semver::Version,
    /// Runtime contract versions the SDK can use.
    requires_runtime: semver::VersionReq,
    /// Host ABI versions the runtime can use.
    requires_host: semver::VersionReq,
    /// SHA-256 of [`RUNTIME_MODULE`].
    module_sha256: [u8; 32],
}

/// Why a runtime identity is refused.
#[derive(Debug, thiserror::Error)]
pub enum SdkError {
    /// Not the SDK's `runtime.json` shape.
    #[error("not the SDK's runtime.json shape: {0}")]
    Json(#[source] serde_json::Error),
    /// The version could not name a directory or a release unambiguously.
    #[error("`{0}` is not an SDK release version")]
    Version(String),
    /// The production runtime module is missing or its digest malformed.
    #[error("it records no SHA-256 of {RUNTIME_MODULE}")]
    Module,
}

/// The managed runtime ABI implemented by this host release.
const HOST_ABI_VERSION: semver::Version = semver::Version::new(0, 1, 0);

impl SdkRuntime {
    pub fn sdk_version(&self) -> &str {
        &self.sdk_version
    }

    /// The profile of this SDK's own module. Package selection can choose
    /// a different installed SDK that satisfies the runtime requirement.
    pub fn profile(&self) -> super::RuntimeVersion {
        super::RuntimeVersion::SharedRuntime {
            sdk_version: self.sdk_version.clone(),
        }
    }

    pub fn runtime_contract(&self) -> &semver::Version {
        &self.runtime_contract
    }

    pub fn requires_runtime(&self) -> &semver::VersionReq {
        &self.requires_runtime
    }

    pub fn requires_host(&self) -> &semver::VersionReq {
        &self.requires_host
    }

    pub fn module_sha256(&self) -> [u8; 32] {
        self.module_sha256
    }

    /// Whether this host implements an ABI the shared runtime accepts.
    pub fn supports_host(&self) -> bool {
        self.requires_host.matches(&HOST_ABI_VERSION)
    }

    /// Bind SDK selection to the exact portable production module.
    pub fn matches(&self, wasm: &[u8]) -> bool {
        use sha2::Digest;
        self.module_sha256 == <[u8; 32]>::from(sha2::Sha256::digest(wasm))
    }

    /// Reads the identity a `runtime.json` records, ignoring the provenance
    /// it also carries.
    pub fn from_json(bytes: &[u8]) -> Result<Self, SdkError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Recorded {
            sdk_version: String,
            runtime_contract: semver::Version,
            requires_runtime: semver::VersionReq,
            requires_host: semver::VersionReq,
            modules: std::collections::BTreeMap<String, Module>,
        }
        #[derive(serde::Deserialize)]
        struct Module {
            sha256: String,
        }
        let recorded: Recorded = serde_json::from_slice(bytes).map_err(SdkError::Json)?;
        let release = !recorded.sdk_version.is_empty()
            && recorded.sdk_version.len() <= 128
            && recorded
                .sdk_version
                .starts_with(|c: char| c.is_ascii_digit())
            && recorded
                .sdk_version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
        if !release {
            return Err(SdkError::Version(recorded.sdk_version));
        }
        let digest = recorded
            .modules
            .get(RUNTIME_MODULE)
            .filter(|module| {
                module
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
            .and_then(|module| hex::decode(&module.sha256).ok())
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or(SdkError::Module)?;
        Ok(Self {
            sdk_version: recorded.sdk_version,
            runtime_contract: recorded.runtime_contract,
            requires_runtime: recorded.requires_runtime,
            requires_host: recorded.requires_host,
            module_sha256: digest,
        })
    }
}
