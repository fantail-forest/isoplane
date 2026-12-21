//! Verify every configured SDK before exposing any package choices.
use super::ConfigurationError;
use isoplane_contracts::identity::{SdkRuntime, RUNTIME_MODULE};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub(crate) const INVENTORY: &str = "inventory.json";
pub(crate) const IDENTITY: &str = "runtime.json";

pub(crate) struct RuntimeInventory(BTreeMap<String, InstalledRuntime>);

/// After the engine takes the selected policies, control only needs
/// membership in the verified SDK set. No file access survives here.
#[derive(Default)]
pub(crate) struct InstalledSdks(BTreeSet<String>);

impl InstalledSdks {
    pub(crate) fn supports(&self, version: &str) -> bool {
        self.0.contains(version)
    }
}

pub(crate) struct InstalledRuntime {
    release: semver::Version,
    identity: SdkRuntime,
    path: PathBuf,
}

pub(crate) enum RuntimeRead {
    Read(std::io::Error),
    Changed,
}

fn read(path: &Path) -> Result<Vec<u8>, ConfigurationError> {
    std::fs::read(path).map_err(|source| ConfigurationError::Read {
        path: path.to_owned(),
        source,
    })
}

impl RuntimeInventory {
    pub(crate) fn load(directory: &Path) -> Result<Self, ConfigurationError> {
        use ConfigurationError::InvalidInventory;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Index {
            sdk_versions: Vec<String>,
        }
        let path = directory.join(INVENTORY);
        let index: Index = serde_json::from_slice(&read(&path)?).map_err(|_| {
            InvalidInventory(format!("{} is not a runtime inventory", path.display()))
        })?;
        if index.sdk_versions.is_empty() {
            return Err(InvalidInventory(format!(
                "{} lists no supported SDK release",
                path.display()
            )));
        }
        let mut entries = BTreeMap::new();
        for version in index.sdk_versions {
            let release = semver::Version::parse(&version)
                .map_err(|_| InvalidInventory("invalid SDK version".into()))?;
            if entries.contains_key(&version) {
                return Err(InvalidInventory(format!(
                    "{} lists SDK {version} twice",
                    path.display()
                )));
            }
            let root = directory.join(&version);
            let record = root.join(IDENTITY);
            let identity = SdkRuntime::from_json(&read(&record)?)
                .map_err(|_| InvalidInventory(format!("{} is refused", record.display())))?;
            if identity.sdk_version() != version {
                return Err(InvalidInventory(format!(
                    "{} disagrees with SDK {version}",
                    record.display()
                )));
            }
            if !identity.supports_host() {
                return Err(InvalidInventory(format!(
                    "installed runtime {version} requires host ABI {}",
                    identity.requires_host()
                )));
            }
            let runtime = InstalledRuntime {
                release,
                identity,
                path: root.join(RUNTIME_MODULE),
            };
            runtime.read()?;
            entries.insert(version, runtime);
        }
        Ok(Self(entries))
    }

    /// Limit package selection to the explicitly approved SDK. An
    /// incompatible package cannot silently switch to a different release.
    pub(crate) fn restrict(mut self, pin: Option<&super::ConfiguredRelease>) -> Self {
        if let Some(pin) = pin {
            self.0.retain(|version, _| version == pin.sdk());
        }
        self
    }

    pub(crate) fn module(
        &self,
        pin: &super::ConfiguredRelease,
    ) -> Result<Vec<u8>, ConfigurationError> {
        let version = pin.sdk();
        self.0
            .get(version)
            .ok_or_else(|| {
                ConfigurationError::InvalidInventory(format!(
                    "runtime release requires SDK {version}"
                ))
            })?
            .read()
    }

    pub(crate) fn into_sdks(self) -> InstalledSdks {
        InstalledSdks(self.0.into_keys().collect())
    }

    pub(crate) fn releases(&self) -> impl Iterator<Item = &InstalledRuntime> {
        self.0.values()
    }
}

impl InstalledRuntime {
    pub(crate) fn sdk(&self) -> &str {
        self.identity.sdk_version()
    }
    pub(crate) fn profile(&self) -> isoplane_contracts::identity::RuntimeVersion {
        self.identity.profile()
    }
    pub(crate) fn release(&self) -> &semver::Version {
        &self.release
    }
    pub(crate) fn contract(&self) -> &semver::Version {
        self.identity.runtime_contract()
    }

    fn read(&self) -> Result<Vec<u8>, ConfigurationError> {
        self.verified_bytes().map_err(|reason| match reason {
            RuntimeRead::Read(source) => ConfigurationError::Read {
                path: self.path.clone(),
                source,
            },
            RuntimeRead::Changed => ConfigurationError::InvalidInventory(format!(
                "runtime for SDK {} differs from its identity",
                self.sdk()
            )),
        })
    }

    /// Recheck the selected bytes immediately before handing them to the
    /// package reader. Never switch releases if the original one moved.
    pub(crate) fn verified_bytes(&self) -> Result<Vec<u8>, RuntimeRead> {
        let bytes = std::fs::read(&self.path).map_err(RuntimeRead::Read)?;
        if !self.identity.matches(&bytes) {
            return Err(RuntimeRead::Changed);
        }
        Ok(bytes)
    }
}
