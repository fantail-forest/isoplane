use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use isoplane_prepare::package::{RuntimeIdentity, RUNTIME_MODULE};
use sha2::Digest;

const INVENTORY: &str = "inventory.json";
const IDENTITY: &str = "runtime.json";

/// The runtimes installed with this node, checked when it starts.
pub struct Runtimes {
    installed: BTreeMap<String, Installed>,
}

struct Installed {
    release: semver::Version,
    identity: RuntimeIdentity,
    module: PathBuf,
}

/// A package resolved to a compatible installed runtime.
pub struct PackageOnRuntime {
    /// The runtime module, checked against its identity.
    pub runtime: Vec<u8>,
    /// The provenance a template prepared from it records.
    pub profile: isoplane_contracts::identity::RuntimeVersion,
    /// The files the package serves.
    pub files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
}

/// Why a package is not prepared on any runtime this node installs.
#[derive(Debug, thiserror::Error)]
pub enum PackageRefusal {
    /// The package itself is malformed.
    #[error(transparent)]
    Package(#[from] isoplane_prepare::package::PackageError),
    /// No installed runtime satisfies the SDK's requirement.
    #[error("the package requires runtime contract {requested}; installed contracts: {supported}")]
    Unsupported {
        requested: String,
        supported: String,
    },
    /// The installed runtime changed after the node checked it.
    #[error("the installed runtime for SDK {sdk_version} no longer matches its identity")]
    Changed { sdk_version: String },
    /// The installed runtime could not be read.
    #[error("reading the installed runtime for SDK {sdk_version}: {source}")]
    Read {
        sdk_version: String,
        #[source]
        source: std::io::Error,
    },
}

impl Runtimes {
    /// Reads the inventory in `directory` and checks every runtime it lists
    /// against its identity.
    pub fn load(directory: &Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Inventory {
            sdk_versions: Vec<String>,
        }
        let path = directory.join(INVENTORY);
        let inventory: Inventory = serde_json::from_slice(
            &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("{} is not a runtime inventory", path.display()))?;
        anyhow::ensure!(
            !inventory.sdk_versions.is_empty(),
            "{} lists no supported SDK release",
            path.display()
        );
        let mut installed = BTreeMap::new();
        for version in inventory.sdk_versions {
            let sdk_release = semver::Version::parse(&version)?;
            let release = directory.join(&version);
            let identity_path = release.join(IDENTITY);
            let identity = RuntimeIdentity::from_json(
                &std::fs::read(&identity_path)
                    .with_context(|| format!("reading {}", identity_path.display()))?,
            )
            .with_context(|| format!("{} is refused", identity_path.display()))?;
            anyhow::ensure!(
                identity.sdk_version == version,
                "{} names SDK {}, not the {version} its inventory lists",
                identity_path.display(),
                identity.sdk_version
            );
            anyhow::ensure!(
                identity.supports_host(),
                "installed runtime {version} requires host ABI {}",
                identity.requires_host
            );
            let entry = Installed {
                release: sdk_release,
                identity,
                module: release.join(RUNTIME_MODULE),
            };
            entry.read()?;
            anyhow::ensure!(
                installed.insert(version.clone(), entry).is_none(),
                "{} lists SDK {version} twice",
                path.display()
            );
        }
        Ok(Self { installed })
    }

    /// The supported SDK releases, for the node's startup record.
    pub fn sdk_versions(&self) -> impl Iterator<Item = &str> {
        self.installed.keys().map(String::as_str)
    }

    /// Whether a runtime is installed for SDK `sdk_version`.
    pub fn supports(&self, sdk_version: &str) -> bool {
        self.installed.contains_key(sdk_version)
    }

    /// Reads `package` within `limits` and resolves the installed runtime it names.
    pub fn resolve(
        &self,
        package: &[u8],
        limits: isoplane_prepare::package::PackageLimits,
    ) -> Result<PackageOnRuntime, PackageRefusal> {
        let package = isoplane_prepare::package::read(package, limits)?;
        let installed = self.select(&package.runtime)?;
        Ok(PackageOnRuntime {
            runtime: installed.read()?,
            profile: isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                sdk_version: installed.identity.sdk_version.clone(),
            },
            files: package.files,
        })
    }

    fn select(&self, identity: &RuntimeIdentity) -> Result<&Installed, PackageRefusal> {
        self.installed
            .values()
            .filter(|entry| {
                identity
                    .requires_runtime
                    .matches(&entry.identity.runtime_contract)
            })
            .max_by_key(|entry| (&entry.identity.runtime_contract, &entry.release))
            .ok_or_else(|| PackageRefusal::Unsupported {
                requested: identity.requires_runtime.to_string(),
                supported: self
                    .installed
                    .values()
                    .map(|entry| entry.identity.runtime_contract.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    }
}

impl Installed {
    fn read(&self) -> Result<Vec<u8>, PackageRefusal> {
        let sdk_version = &self.identity.sdk_version;
        let bytes = std::fs::read(&self.module).map_err(|source| PackageRefusal::Read {
            sdk_version: sdk_version.clone(),
            source,
        })?;
        if <[u8; 32]>::from(sha2::Sha256::digest(&bytes)) != self.identity.module_sha256 {
            return Err(PackageRefusal::Changed {
                sdk_version: sdk_version.clone(),
            });
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODULE: &[u8] = b"\0asm\x01\0\0\0";

    fn identity_json(version: &str, module: &[u8]) -> String {
        format!(
            r#"{{"runtimeContract":"{version}","requiresRuntime":"^{version}","requiresHost":"^0.1.0","sdkVersion":"{version}","sourceRevision":"test","modules":{{"{RUNTIME_MODULE}":{{"sha256":"{}"}}}}}}"#,
            hex::encode(sha2::Sha256::digest(module))
        )
    }

    /// An installation supporting `versions`, each with [`MODULE`].
    fn installation(versions: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("installation");
        for version in versions {
            let release = root.path().join(version);
            std::fs::create_dir(&release).expect("release directory");
            std::fs::write(release.join(RUNTIME_MODULE), MODULE).expect("module");
            std::fs::write(release.join(IDENTITY), identity_json(version, MODULE))
                .expect("identity");
        }
        std::fs::write(
            root.path().join(INVENTORY),
            serde_json::json!({ "sdkVersions": versions }).to_string(),
        )
        .expect("inventory");
        root
    }

    fn identity(version: &str, module: &[u8]) -> RuntimeIdentity {
        RuntimeIdentity::from_json(identity_json(version, module).as_bytes()).expect("identity")
    }

    #[test]
    fn equal_runtime_contracts_record_the_newest_sdk_in_the_prepared_profile() {
        let root = installation(&["1.0.2", "1.0.10"]);
        let mut receipt: serde_json::Value =
            serde_json::from_str(&identity_json("1.0.10", MODULE)).unwrap();
        receipt["runtimeContract"] = "1.0.2".into();
        std::fs::write(
            root.path().join("1.0.10").join(IDENTITY),
            receipt.to_string(),
        )
        .unwrap();
        let runtimes = Runtimes::load(root.path()).unwrap();
        let manifest = toml::from_str("name = 'app'").unwrap();
        let resolved = runtimes
            .resolve(
                &package(&identity_json("1.0.0", MODULE), 1),
                isoplane_prepare::package::PackageLimits::of(&manifest),
            )
            .unwrap();
        assert_eq!(
            resolved.profile.shared_runtime_sdk_version(),
            Some("1.0.10")
        );
    }

    #[test]
    fn a_package_for_an_unsupported_release_is_refused_naming_the_supported_ones() {
        let root = installation(&["1.0.0"]);
        let runtimes = Runtimes::load(root.path()).expect("loads");
        let refusal = runtimes.select(&identity("2.0.0", MODULE));
        assert!(
            matches!(&refusal, Err(PackageRefusal::Unsupported { supported, .. }) if supported == "1.0.0"),
            "a customer must learn which SDK releases the platform runs"
        );
    }

    #[test]
    fn an_older_sdk_selects_the_highest_compatible_installed_runtime() {
        let root = installation(&["0.1.2", "0.1.10", "0.2.0"]);
        let runtimes = Runtimes::load(root.path()).expect("loads");
        let installed = runtimes
            .select(&identity("0.1.0", b"older module"))
            .expect("compatible");
        assert_eq!(installed.identity.sdk_version, "0.1.10");
        assert_eq!(installed.read().unwrap(), MODULE);
    }

    #[test]
    fn an_installed_runtime_requiring_a_newer_host_is_refused() {
        let root = installation(&["0.1.0"]);
        let mut receipt: serde_json::Value =
            serde_json::from_str(&identity_json("0.1.0", MODULE)).unwrap();
        receipt["requiresHost"] = "^0.2.0".into();
        std::fs::write(
            root.path().join("0.1.0").join(IDENTITY),
            receipt.to_string(),
        )
        .unwrap();
        assert!(Runtimes::load(root.path()).is_err());
    }

    #[test]
    fn an_installed_runtime_changed_after_startup_is_refused() {
        let root = installation(&["1.0.0"]);
        let runtimes = Runtimes::load(root.path()).expect("loads");
        std::fs::write(root.path().join("1.0.0").join(RUNTIME_MODULE), b"changed")
            .expect("replace the module");
        assert!(
            matches!(
                runtimes
                    .select(&identity("1.0.0", MODULE))
                    .and_then(Installed::read),
                Err(PackageRefusal::Changed { .. })
            ),
            "only the runtime the installation recorded may be prepared"
        );
    }

    #[test]
    fn an_installation_whose_runtime_differs_from_its_identity_does_not_load() {
        let root = installation(&["1.0.0"]);
        std::fs::write(root.path().join("1.0.0").join(RUNTIME_MODULE), b"changed")
            .expect("replace the module");
        assert!(
            Runtimes::load(root.path()).is_err(),
            "a node must not start on runtimes that differ from their identity"
        );
    }

    #[test]
    fn an_inventory_listing_a_release_under_another_name_does_not_load() {
        let root = installation(&["1.0.0"]);
        std::fs::write(
            root.path().join("1.0.0").join(IDENTITY),
            identity_json("1.0.1", MODULE),
        )
        .expect("mislabel the release");
        assert!(
            Runtimes::load(root.path()).is_err(),
            "each listed release must hold the runtime released with it"
        );
    }

    #[test]
    fn a_package_of_many_empty_files_is_refused_before_its_runtime_is_resolved() {
        let root = installation(&["1.0.0"]);
        let runtimes = Runtimes::load(root.path()).expect("loads");
        let mut builder = tar::Builder::new(Vec::new());
        for index in 0..8 {
            let mut header = tar::Header::new_ustar();
            header.set_size(0);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            builder
                .append_data(&mut header, format!("assets/{index}"), std::io::empty())
                .expect("entry");
        }
        let archive = builder.into_inner().expect("archive");
        let mut manifest: isoplane_contracts::config::AppManifest =
            toml::from_str("name = \"app\"").expect("a minimal manifest");
        manifest.validation_limits.max_package_files = 4;
        assert!(
            matches!(
                runtimes.resolve(
                    &archive,
                    isoplane_prepare::package::PackageLimits::of(&manifest)
                ),
                Err(PackageRefusal::Package(
                    isoplane_prepare::package::PackageError::TooManyFiles { limit: 4 }
                ))
            ),
            "a node must refuse a package of costless files at its file limit"
        );
    }

    fn package(identity: &str, assembly: usize) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, contents) in [
            ("runtime.json", identity.as_bytes().to_vec()),
            ("application.json", b"{}".to_vec()),
            ("assemblies/App.dll", vec![0; assembly]),
        ] {
            let mut header = tar::Header::new_ustar();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            builder
                .append_data(&mut header, path, contents.as_slice())
                .expect("entry");
        }
        builder.into_inner().expect("archive")
    }

    #[test]
    fn a_package_is_held_to_the_configured_size() {
        let root = installation(&["1.0.0"]);
        let runtimes = Runtimes::load(root.path()).expect("loads");
        let manifest: isoplane_contracts::config::AppManifest =
            toml::from_str("name = \"app\"").expect("an application manifest");
        let limits = isoplane_prepare::package::PackageLimits::of(&manifest);
        let maximum_package_bytes = 50 << 20;
        let identity = identity_json("1.0.0", MODULE);
        let assembly_bytes = maximum_package_bytes - identity.len() - 2;
        assert!(
            runtimes
                .resolve(&package(&identity, assembly_bytes), limits)
                .is_ok(),
            "a 50 MiB package must be admitted within the configured limit"
        );
        assert!(
            matches!(
                runtimes.resolve(&package(&identity, assembly_bytes + 1), limits),
                Err(PackageRefusal::Package(
                    isoplane_prepare::package::PackageError::TooLarge { .. }
                ))
            ),
            "a package one byte over 50 MiB must be refused within the configured limit"
        );
    }

    #[test]
    fn an_empty_inventory_does_not_load() {
        let root = installation(&[]);
        assert!(
            Runtimes::load(root.path()).is_err(),
            "a node configured for packages must support at least one SDK release"
        );
    }
}
