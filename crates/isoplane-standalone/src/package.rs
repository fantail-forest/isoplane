//! Admit a bounded application archive against a verified runtime inventory.
use crate::configuration::{InstalledRuntime, RuntimeInventory, RuntimeRead};
use isoplane_contracts::identity::SdkRuntime;
use std::path::Path;

pub(crate) struct ApplicationPackageReader {
    inventory: RuntimeInventory,
}

use isoplane_local::catalog::archive::{ArchiveError, ArchiveLimits};
use isoplane_local::catalog::AdmittedPackage;

pub(crate) struct PackageInput<'a> {
    pub(crate) path: &'a Path,
    pub(crate) policy: &'a isoplane_contracts::config::AppManifest,
}

/// Why a package is not prepared on any runtime this node installs.
#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    #[error("reading {subject}: {source}")]
    Read {
        subject: String,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Limit(ArchiveError),
    #[error(transparent)]
    Format(ArchiveError),
    #[error(transparent)]
    InvalidPath(ArchiveError),
    #[error(transparent)]
    Duplicate(ArchiveError),
    #[error(transparent)]
    Manifest(ArchiveError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
}

impl From<ArchiveError> for PackageError {
    fn from(error: ArchiveError) -> Self {
        use ArchiveError::*;
        match error {
            Read(source) => Self::Read {
                subject: "the application package".into(),
                source,
            },
            Encoded { .. } | TooManyFiles { .. } | TooLarge { .. } | ManifestTooLarge { .. } => {
                Self::Limit(error)
            }
            Archive(_) | NotAFile { .. } => Self::Format(error),
            Path { .. } | Unexpected { .. } | ReservedAsset { .. } => Self::InvalidPath(error),
            Files(_) => Self::Duplicate(error),
            NoManifest => Self::Manifest(error),
            Runtime(_) | NoRuntime | AmbiguousRuntime => {
                Self::Runtime(RuntimeError::Requirement(error))
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Requirement(ArchiveError),
    /// No installed runtime satisfies the SDK's requirement.
    #[error("the package requires runtime contract {requested}; installed contracts: {supported}")]
    Unsupported {
        requested: String,
        supported: String,
    },
    /// The installed runtime changed after the node checked it.
    #[error("the installed runtime for SDK {sdk_version} no longer matches its identity")]
    Changed { sdk_version: String },
}

impl ApplicationPackageReader {
    pub(crate) fn new(inventory: RuntimeInventory) -> Self {
        Self { inventory }
    }

    fn module(runtime: &InstalledRuntime) -> Result<Vec<u8>, PackageError> {
        runtime.verified_bytes().map_err(|error| match error {
            RuntimeRead::Read(source) => PackageError::Read {
                subject: format!("the installed runtime for SDK {}", runtime.sdk()),
                source,
            },
            RuntimeRead::Changed => PackageError::Runtime(RuntimeError::Changed {
                sdk_version: runtime.sdk().into(),
            }),
        })
    }

    /// Read bounded portable content. The archive cannot supply the module.
    pub(crate) fn read(&self, input: PackageInput<'_>) -> Result<AdmittedPackage, PackageError> {
        let limits = ArchiveLimits::of(input.policy);
        let archive = retry_read(|| limits.read(input.path).map_err(PackageError::from))?;
        let runtime = self.select(&archive.runtime)?;
        let module = retry_read(|| Self::module(runtime))?;
        Ok(AdmittedPackage {
            module: isoplane_sandbox::wasm_sandbox::ModuleInput::new(&module),
            runtime: runtime.profile(),
            files: archive.files,
        })
    }

    fn select(&self, identity: &SdkRuntime) -> Result<&InstalledRuntime, PackageError> {
        self.inventory
            .releases()
            .filter(|entry| identity.requires_runtime().matches(entry.contract()))
            .max_by_key(|entry| (entry.contract(), entry.release()))
            .ok_or_else(|| {
                PackageError::Runtime(RuntimeError::Unsupported {
                    requested: identity.requires_runtime().to_string(),
                    supported: self
                        .inventory
                        .releases()
                        .map(|entry| entry.contract().to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                })
            })
    }
}

// Reopen a failed file once from the beginning. Keep the original limits
// or selected release outside the retry. Invalid contents are final.
fn retry_read<T>(read: impl Fn() -> Result<T, PackageError>) -> Result<T, PackageError> {
    match read() {
        Err(PackageError::Read { .. }) => read(),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::{ConfigurationError, IDENTITY, INVENTORY};
    use isoplane_contracts::identity::RUNTIME_MODULE;
    use sha2::Digest;
    impl ApplicationPackageReader {
        fn read_fixture(
            &self,
            bytes: &[u8],
            policy: &isoplane_contracts::config::AppManifest,
        ) -> Result<AdmittedPackage, PackageError> {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), bytes).unwrap();
            self.read(PackageInput {
                path: file.path(),
                policy,
            })
        }
    }

    fn checked(directory: &Path) -> Result<ApplicationPackageReader, ConfigurationError> {
        RuntimeInventory::load(directory).map(ApplicationPackageReader::new)
    }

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

    fn identity(version: &str, module: &[u8]) -> SdkRuntime {
        SdkRuntime::from_json(identity_json(version, module).as_bytes()).expect("identity")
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
        let runtimes = checked(root.path()).unwrap();
        let manifest = toml::from_str("name = 'app'").unwrap();
        let resolved = runtimes
            .read_fixture(&package(&identity_json("1.0.0", MODULE), 1), &manifest)
            .unwrap();
        assert_eq!(
            resolved.runtime.shared_runtime_sdk_version(),
            Some("1.0.10")
        );
    }

    #[test]
    fn a_package_for_an_unsupported_release_is_refused_naming_the_supported_ones() {
        let root = installation(&["1.0.0"]);
        let runtimes = checked(root.path()).expect("loads");
        let refusal = runtimes.select(&identity("2.0.0", MODULE));
        assert!(
            matches!(&refusal, Err(PackageError::Runtime(RuntimeError::Unsupported { supported, .. })) if supported == "1.0.0"),
            "a customer must learn which SDK releases the platform runs"
        );
    }

    #[test]
    fn an_older_sdk_selects_the_highest_compatible_installed_runtime() {
        let root = installation(&["0.1.2", "0.1.10", "0.2.0"]);
        let runtimes = checked(root.path()).expect("loads");
        let installed = runtimes
            .select(&identity("0.1.0", b"older module"))
            .expect("compatible");
        assert_eq!(installed.sdk(), "0.1.10");
        assert_eq!(ApplicationPackageReader::module(installed).unwrap(), MODULE);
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
        assert!(checked(root.path()).is_err());
    }

    #[test]
    fn an_installed_runtime_changed_after_startup_is_refused() {
        let root = installation(&["1.0.0"]);
        let runtimes = checked(root.path()).expect("loads");
        std::fs::write(root.path().join("1.0.0").join(RUNTIME_MODULE), b"changed")
            .expect("replace the module");
        assert!(
            matches!(
                runtimes
                    .select(&identity("1.0.0", MODULE))
                    .and_then(ApplicationPackageReader::module),
                Err(PackageError::Runtime(RuntimeError::Changed { .. }))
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
            checked(root.path()).is_err(),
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
            checked(root.path()).is_err(),
            "each listed release must hold the runtime released with it"
        );
    }

    #[test]
    fn a_package_of_many_empty_files_is_refused_before_its_runtime_is_resolved() {
        let root = installation(&["1.0.0"]);
        let runtimes = checked(root.path()).expect("loads");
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
                runtimes.read_fixture(&archive, &manifest),
                Err(PackageError::Limit(
                    isoplane_local::catalog::archive::ArchiveError::TooManyFiles { limit: 4 }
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
        let runtimes = checked(root.path()).expect("loads");
        let manifest: isoplane_contracts::config::AppManifest =
            toml::from_str("name = \"app\"").expect("an application manifest");
        let maximum_package_bytes = 50 << 20;
        let identity = identity_json("1.0.0", MODULE);
        let assembly_bytes = maximum_package_bytes - identity.len() - 2;
        assert!(
            runtimes
                .read_fixture(&package(&identity, assembly_bytes), &manifest)
                .is_ok(),
            "a 50 MiB package must be admitted within the configured limit"
        );
        assert!(
            matches!(
                runtimes.read_fixture(&package(&identity, assembly_bytes + 1), &manifest),
                Err(PackageError::Limit(
                    isoplane_local::catalog::archive::ArchiveError::TooLarge { .. }
                ))
            ),
            "a package one byte over 50 MiB must be refused within the configured limit"
        );
    }

    #[test]
    fn an_empty_inventory_does_not_load() {
        let root = installation(&[]);
        assert!(
            checked(root.path()).is_err(),
            "a node configured for packages must support at least one SDK release"
        );
    }
}
