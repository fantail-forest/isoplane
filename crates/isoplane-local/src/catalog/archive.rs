use isoplane_contracts::guest::filesystem::{APPLICATION_PACKAGE_ROOT, HOST_ROOT};
use isoplane_sandbox::wasm_sandbox::{FileSystemError, GuestFile, GuestFileSystem};

const MANIFEST: &str = "application.json";
const ASSEMBLIES: &str = "assemblies/";
const ASSETS: &str = "assets/";
const RUNTIME: &str = "runtime.json";
/// The production runtime module the SDK carries, as its `runtime.json` names it.
pub const RUNTIME_MODULE: &str = "Isoplane.MonoRuntime.wasm";
/// A runtime identity is a few hundred bytes; this bounds reading a hostile one.
const RUNTIME_IDENTITY_BYTES: u64 = 64 * 1024;

/// Why a package archive is refused.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("encoded application package exceeds {limit} bytes")]
    Encoded { limit: u64 },
    #[error("reading the application package: {0}")]
    Read(#[source] std::io::Error),
    /// The archive is not a readable tar.
    #[error("reading the package archive: {0}")]
    Archive(#[source] std::io::Error),
    /// Links and devices have no meaning in a package.
    #[error("package entry `{path}` is not a regular file")]
    NotAFile { path: String },
    /// A path that could name the same file two ways, or escape its directory.
    #[error("package entry `{path}` is not a normalised relative path")]
    Path { path: String },
    /// An entry the bundle format does not define.
    #[error("package entry `{path}` is outside {MANIFEST}, {ASSEMBLIES} and {ASSETS}")]
    Unexpected { path: String },
    /// An asset that would be served where the host serves its own files.
    #[error("package asset `{path}` would be served beneath the host's {HOST_ROOT}")]
    ReservedAsset { path: String },
    /// The package names no entry assembly or factory.
    #[error("the package has no {MANIFEST}")]
    NoManifest,
    /// The package names no runtime to run on.
    #[error("the package has no {RUNTIME}; build it with an SDK that carries its shared runtime")]
    NoRuntime,
    /// The package's files add up to more than its size limit.
    #[error(
        "the package holds more than {limit_bytes} bytes uncompressed, its application size limit"
    )]
    TooLarge { limit_bytes: u64 },
    /// The package holds more files than its limit.
    #[error("the package holds more than {limit} files")]
    TooManyFiles { limit: u32 },
    /// The package's manifest is larger than its limit.
    #[error("the package's {MANIFEST} is larger than {limit_bytes} bytes")]
    ManifestTooLarge { limit_bytes: u64 },
    /// The package's runtime identity is unreadable or ambiguous.
    #[error("the package's {RUNTIME} is refused: {0}")]
    Runtime(#[from] RequirementError),
    /// Two entries serve the same path, or a file where another needs a directory.
    #[error(transparent)]
    Files(#[from] FileSystemError),
}

/// A package as the host prepares it.
#[derive(Debug)]
pub struct ApplicationArchive {
    /// The files the host serves while preparing and running it.
    pub files: GuestFileSystem,
    /// The runtime it was built against.
    pub runtime: RuntimeRequirement,
}

/// What a package may hold.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveLimits {
    /// Uncompressed bytes of every file it holds.
    pub bytes: u64,
    /// Files it holds.
    pub files: u32,
    /// Bytes of its `application.json`.
    pub manifest_bytes: u64,
}

impl ArchiveLimits {
    /// PAX headers, long names and padding have a separate bound.
    pub fn encoded_bytes(self) -> u64 {
        self.bytes
            .saturating_add(u64::from(self.files).saturating_mul(8192))
            .saturating_add(10240)
    }

    pub fn read(self, path: &std::path::Path) -> Result<ApplicationArchive, ArchiveError> {
        use std::io::Read;
        let mut archive = Vec::new();
        std::fs::File::open(path)
            .map_err(ArchiveError::Read)?
            .take(self.encoded_bytes().saturating_add(1))
            .read_to_end(&mut archive)
            .map_err(ArchiveError::Read)?;
        decode(&archive, self)
    }

    /// The limits `manifest`'s application is held to.
    pub fn of(manifest: &isoplane_contracts::config::AppManifest) -> Self {
        Self {
            bytes: manifest.effective_limits().package_bytes,
            files: manifest.validation_limits.max_package_files,
            manifest_bytes: manifest.validation_limits.max_package_manifest_bytes,
        }
    }
}

/// Admit records in archive order. Verify each header before allocating
/// its body and build the immutable tree only after finding the manifest.
pub fn decode(archive: &[u8], limits: ArchiveLimits) -> Result<ApplicationArchive, ArchiveError> {
    if archive.len() as u64 > limits.encoded_bytes() {
        return Err(ArchiveError::Encoded {
            limit: limits.encoded_bytes(),
        });
    }
    let mut reader = ArchiveReader {
        limits,
        files: Vec::new(),
        runtime: None,
        has_manifest: false,
        count: 0,
        decoded: 0,
    };
    let mut archive = tar::Archive::new(archive);
    for entry in archive.entries().map_err(ArchiveError::Archive)? {
        reader.include(entry.map_err(ArchiveError::Archive)?)?;
    }
    reader.finish()
}

struct ArchiveReader {
    limits: ArchiveLimits,
    files: Vec<GuestFile>,
    runtime: Option<RuntimeRequirement>,
    has_manifest: bool,
    count: u64,
    decoded: u64,
}

impl ArchiveReader {
    fn include(&mut self, entry: tar::Entry<'_, impl std::io::Read>) -> Result<(), ArchiveError> {
        let name = String::from_utf8(entry.path_bytes().into_owned()).map_err(|error| {
            ArchiveError::Path {
                path: String::from_utf8_lossy(error.as_bytes()).into_owned(),
            }
        })?;
        if !entry.header().entry_type().is_file() {
            return Err(ArchiveError::NotAFile { path: name });
        }
        self.count += 1;
        if self.count > u64::from(self.limits.files) {
            return Err(ArchiveError::TooManyFiles {
                limit: self.limits.files,
            });
        }
        self.decoded = self
            .decoded
            .checked_add(entry.size())
            .filter(|size| *size <= self.limits.bytes)
            .ok_or(ArchiveError::TooLarge {
                limit_bytes: self.limits.bytes,
            })?;
        match name.as_str() {
            RUNTIME => {
                if self.runtime.is_some() || entry.size() > RUNTIME_IDENTITY_BYTES {
                    return Err(RequirementError::Ambiguous.into());
                }
                self.runtime = Some(RuntimeRequirement::from_json(&contents(entry)?)?);
                return Ok(());
            }
            MANIFEST => {
                if entry.size() > self.limits.manifest_bytes {
                    return Err(ArchiveError::ManifestTooLarge {
                        limit_bytes: self.limits.manifest_bytes,
                    });
                }
                self.has_manifest = true;
            }
            _ => {}
        }
        let path = map_file(&name)?;
        let modified = entry.header().mtime().map_err(ArchiveError::Archive)?;
        self.files.push(GuestFile {
            path,
            modified_ns: modified.saturating_mul(1_000_000_000),
            bytes: contents(entry)?.into(),
        });
        Ok(())
    }

    fn finish(self) -> Result<ApplicationArchive, ArchiveError> {
        if !self.has_manifest {
            return Err(ArchiveError::NoManifest);
        }
        Ok(ApplicationArchive {
            files: GuestFileSystem::new(self.files)?,
            runtime: self.runtime.ok_or(ArchiveError::NoRuntime)?,
        })
    }
}

fn contents(mut entry: tar::Entry<'_, impl std::io::Read>) -> Result<Vec<u8>, ArchiveError> {
    // A malformed size in an untrusted header must never reserve that many
    // bytes in advance. Accept only a complete regular file.
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut bytes).map_err(ArchiveError::Archive)?;
    if bytes.len() as u64 != entry.size() {
        return Err(ArchiveError::Archive(
            std::io::ErrorKind::UnexpectedEof.into(),
        ));
    }
    Ok(bytes)
}

/// The runtime ABI and compatibility requirement embedded by an SDK.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeRequirement {
    /// The SDK release that carries the runtime.
    pub sdk_version: String,
    /// Runtime contract implemented by the module.
    pub runtime_contract: semver::Version,
    /// Runtime contract versions the SDK can use.
    pub requires_runtime: semver::VersionReq,
    /// Host ABI versions the runtime can use.
    pub requires_host: semver::VersionReq,
    /// SHA-256 of [`RUNTIME_MODULE`].
    pub module_sha256: [u8; 32],
}

/// Why a runtime identity is refused.
#[derive(Debug, thiserror::Error)]
pub enum RequirementError {
    /// Not the SDK's `runtime.json` shape.
    #[error("not the SDK's runtime.json shape: {0}")]
    Json(#[source] serde_json::Error),
    /// The version could not name a directory or a release unambiguously.
    #[error("`{0}` is not an SDK release version")]
    Version(String),
    /// The production runtime module is missing or its digest malformed.
    #[error("it records no SHA-256 of {RUNTIME_MODULE}")]
    Module,
    /// More than one identity, or one too large to be genuine.
    #[error("a package carries exactly one small runtime identity")]
    Ambiguous,
}

/// The managed runtime ABI implemented by this host release.
const HOST_ABI_VERSION: semver::Version = semver::Version::new(0, 1, 0);

impl RuntimeRequirement {
    /// Whether this host implements an ABI the shared runtime accepts.
    pub fn supports_host(&self) -> bool {
        self.requires_host.matches(&HOST_ABI_VERSION)
    }

    /// Reads the identity a `runtime.json` records, ignoring the provenance
    /// it also carries.
    pub fn from_json(bytes: &[u8]) -> Result<Self, RequirementError> {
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
        let recorded: Recorded = serde_json::from_slice(bytes).map_err(RequirementError::Json)?;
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
            return Err(RequirementError::Version(recorded.sdk_version));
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
            .ok_or(RequirementError::Module)?;
        Ok(Self {
            sdk_version: recorded.sdk_version,
            runtime_contract: recorded.runtime_contract,
            requires_runtime: recorded.requires_runtime,
            requires_host: recorded.requires_host,
            module_sha256: digest,
        })
    }
}

fn map_file(path: &str) -> Result<String, ArchiveError> {
    let normalised = !path.is_empty()
        && !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|component| !matches!(component, "" | "." | ".."));
    if !normalised {
        return Err(ArchiveError::Path { path: path.into() });
    }
    if path == MANIFEST || path.starts_with(ASSEMBLIES) {
        return Ok(format!("{APPLICATION_PACKAGE_ROOT}/{path}"));
    }
    let Some(asset) = path.strip_prefix(ASSETS) else {
        return Err(ArchiveError::Unexpected { path: path.into() });
    };
    let served = format!("/{asset}");
    if served == HOST_ROOT || served.starts_with(&format!("{HOST_ROOT}/")) {
        return Err(ArchiveError::ReservedAsset { path: path.into() });
    }
    Ok(served)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: &[u8] = br#"{"runtimeContract":"0.1.0","requiresRuntime":"^0.1.0","requiresHost":"^0.1.0","sdkVersion":"1.2.3-test","sourceRevision":"abc","modules":{"Isoplane.MonoRuntime.wasm":{"sha256":"00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"}}}"#;

    /// The time every test entry carries: 2026-01-02T03:04:05Z.
    const MODIFIED_SECS: u64 = 1_767_323_045;

    /// A package with `entries` built against the runtime [`IDENTITY`] names.
    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut all = vec![("runtime.json", IDENTITY)];
        all.extend_from_slice(entries);
        entries_only(&all)
    }

    fn entries_only(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, bytes) in entries {
            let mut header = tar::Header::new_ustar();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(MODIFIED_SECS);
            header.set_entry_type(tar::EntryType::Regular);
            builder
                .append_data(&mut header, path, *bytes)
                .expect("append a test entry");
        }
        builder.into_inner().expect("finish the test archive")
    }

    /// Writes `path` into the header's name field unchecked, as a hostile
    /// archive would, since the builder refuses to.
    fn hostile(path: &str) -> Vec<u8> {
        let mut header = tar::Header::new_ustar();
        header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        header.set_size(1);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(&[b'x'; 512]);
        bytes.extend_from_slice(&[0; 1024]);
        bytes
    }

    fn application_files(archive: &[u8]) -> Result<GuestFileSystem, ArchiveError> {
        decode(archive, UNBOUNDED).map(|package| package.files)
    }

    fn paths(files: &GuestFileSystem) -> Vec<&str> {
        files
            .files()
            .iter()
            .map(|file| file.path.as_str())
            .collect()
    }

    #[test]
    fn the_encoded_ceiling_is_inclusive_and_checked_before_archive_decoding() {
        let limits = ArchiveLimits {
            files: 0,
            bytes: 0,
            manifest_bytes: 0,
        };
        let mut bytes = vec![0; 10240];
        assert!(matches!(
            decode(&bytes, limits),
            Err(ArchiveError::NoManifest)
        ));
        bytes.push(0);
        assert!(matches!(
            decode(&bytes, limits),
            Err(ArchiveError::Encoded { limit: 10240 })
        ));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        assert!(matches!(
            limits.read(file.path()),
            Err(ArchiveError::Encoded { limit: 10240 })
        ));
    }

    const UNBOUNDED: ArchiveLimits = ArchiveLimits {
        bytes: u64::MAX,
        files: u32::MAX,
        manifest_bytes: u64::MAX,
    };

    #[test]
    fn a_package_is_measured_by_the_uncompressed_bytes_of_every_file_it_holds() {
        let package = archive(&[
            ("application.json", b"{}"),
            ("assemblies/App.dll", &[0; 100]),
        ]);
        let size = (IDENTITY.len() + 2 + 100) as u64;
        let limited = |bytes| ArchiveLimits { bytes, ..UNBOUNDED };
        assert!(
            decode(&package, limited(size)).is_ok(),
            "a package exactly at its limit must be admitted"
        );
        assert!(
            matches!(decode(&package, limited(size - 1)), Err(ArchiveError::TooLarge { limit_bytes }) if limit_bytes == size - 1),
            "a package one byte over its limit must be refused"
        );
    }

    #[test]
    fn a_package_of_many_empty_files_is_refused_at_its_file_limit() {
        let names: Vec<String> = (0..64).map(|index| format!("assets/{index}")).collect();
        let mut entries: Vec<(&str, &[u8])> = vec![("application.json", b"{}")];
        entries.extend(names.iter().map(|name| (name.as_str(), b"".as_slice())));
        let package = archive(&entries);
        let limited = |files| ArchiveLimits { files, ..UNBOUNDED };
        assert!(
            decode(&package, limited(66)).is_ok(),
            "a package exactly at its file limit must be admitted"
        );
        assert!(
            matches!(
                decode(&package, limited(65)),
                Err(ArchiveError::TooManyFiles { limit: 65 })
            ),
            "files that cost no bytes must still count against the file limit"
        );
    }

    #[test]
    fn a_package_manifest_over_its_limit_is_refused() {
        let manifest = [b' '; 100];
        let package = archive(&[("application.json", &manifest)]);
        let limited = |manifest_bytes| ArchiveLimits {
            manifest_bytes,
            ..UNBOUNDED
        };
        assert!(
            decode(&package, limited(100)).is_ok(),
            "a manifest exactly at its limit must be admitted"
        );
        assert!(
            matches!(
                decode(&package, limited(99)),
                Err(ArchiveError::ManifestTooLarge { limit_bytes: 99 })
            ),
            "a manifest over its limit must be refused before it is read"
        );
    }

    #[test]
    fn a_package_serves_its_manifest_and_assemblies_beneath_the_package_root_and_assets_at_the_content_root(
    ) {
        let files = application_files(&archive(&[
            ("application.json", b"{}"),
            ("assemblies/App.dll", b"il"),
            ("assemblies/de/App.resources.dll", b"il"),
            ("assets/wwwroot/site.css", b"css"),
        ]))
        .expect("a well-formed package maps");
        let mut served = paths(&files);
        served.sort_unstable();
        assert_eq!(
            served,
            [
                "/.isoplane/package/application.json",
                "/.isoplane/package/assemblies/App.dll",
                "/.isoplane/package/assemblies/de/App.resources.dll",
                "/wwwroot/site.css",
            ],
            "the runtime's loader and the application must find each entry where the host serves it"
        );
    }

    #[test]
    fn a_package_without_a_manifest_is_refused() {
        assert!(
            matches!(
                application_files(&archive(&[("assemblies/App.dll", b"il")])),
                Err(ArchiveError::NoManifest)
            ),
            "a package must name its entry assembly and factory"
        );
    }

    #[test]
    fn an_asset_beneath_the_host_root_is_refused() {
        for asset in [
            "assets/.isoplane/package/application.json",
            "assets/.isoplane",
        ] {
            assert!(
                matches!(
                    application_files(&archive(&[("application.json", b"{}"), (asset, b"x")])),
                    Err(ArchiveError::ReservedAsset { .. })
                ),
                "an asset must not shadow what the host serves: {asset}"
            );
        }
    }

    #[test]
    fn an_entry_the_bundle_format_does_not_define_is_refused() {
        assert!(
            matches!(
                application_files(&archive(&[("application.json", b"{}"), ("App.dll", b"il")])),
                Err(ArchiveError::Unexpected { .. })
            ),
            "only the manifest, assemblies and assets may be served"
        );
    }

    #[test]
    fn an_ambiguous_or_escaping_path_is_refused() {
        for path in [
            "assets/../escape",
            "assets/./a",
            "assets//a",
            "/assets/a",
            "assets/a\\b",
        ] {
            assert!(
                matches!(
                    application_files(&hostile(path)),
                    Err(ArchiveError::Path { .. })
                ),
                "an entry must name one file inside its directory: {path:?}"
            );
        }
    }

    #[test]
    fn a_link_is_refused() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder
            .append_link(&mut header, "assets/passwd", "/etc/passwd")
            .expect("append a link");
        let bytes = builder.into_inner().expect("finish the archive");
        assert!(
            matches!(
                application_files(&bytes),
                Err(ArchiveError::NotAFile { .. })
            ),
            "a link must not stand in for content"
        );
    }

    #[test]
    fn two_entries_serving_one_path_are_refused() {
        assert!(
            matches!(
                application_files(&archive(&[
                    ("application.json", b"{}"),
                    ("assets/a", b"1"),
                    ("assets/a", b"2"),
                ])),
                Err(ArchiveError::Files(FileSystemError::DuplicatePath { .. }))
            ),
            "a later entry must not silently replace an earlier one"
        );
    }

    #[test]
    fn a_package_names_the_runtime_it_was_built_against_and_does_not_serve_it() {
        let package =
            decode(&archive(&[("application.json", b"{}")]), UNBOUNDED).expect("a package maps");
        assert_eq!(
            (
                package.runtime.sdk_version.as_str(),
                package.runtime.module_sha256[..4].to_vec()
            ),
            ("1.2.3-test", vec![0x00, 0x11, 0x22, 0x33]),
            "the host must run a package on the runtime its runtime.json names"
        );
        assert_eq!(
            paths(&package.files),
            ["/.isoplane/package/application.json"],
            "the runtime identity is the platform's to decode, not the guest's"
        );
    }

    #[test]
    fn a_package_without_a_runtime_identity_is_refused() {
        assert!(
            matches!(
                decode(&entries_only(&[("application.json", b"{}")]), UNBOUNDED),
                Err(ArchiveError::NoRuntime)
            ),
            "a package the host cannot match to a runtime must not be prepared"
        );
    }

    #[test]
    fn an_unreadable_or_repeated_runtime_identity_is_refused() {
        let digest =
            "\"sha256\":\"00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\"";
        let path_version = format!("{{\"runtimeContract\":\"0.1.0\",\"requiresRuntime\":\"^0.1.0\",\"requiresHost\":\"^0.1.0\",\"sdkVersion\":\"../1\",\"modules\":{{\"Isoplane.MonoRuntime.wasm\":{{{digest}}}}}}}");
        let other_module =
            format!("{{\"runtimeContract\":\"0.1.0\",\"requiresRuntime\":\"^0.1.0\",\"requiresHost\":\"^0.1.0\",\"sdkVersion\":\"1.0\",\"modules\":{{\"Other.wasm\":{{{digest}}}}}}}");
        let short_digest = r#"{"runtimeContract":"0.1.0","requiresRuntime":"^0.1.0","requiresHost":"^0.1.0","sdkVersion":"1.0","modules":{"Isoplane.MonoRuntime.wasm":{"sha256":"0011"}}}"#;
        for (identity, expected) in [
            (b"not json".as_slice(), "Json"),
            (path_version.as_bytes(), "Version"),
            (other_module.as_bytes(), "Module"),
            (short_digest.as_bytes(), "Module"),
        ] {
            let refused = decode(
                &entries_only(&[("runtime.json", identity), ("application.json", b"{}")]),
                UNBOUNDED,
            );
            let variant = match refused {
                Err(ArchiveError::Runtime(RequirementError::Json(_))) => "Json",
                Err(ArchiveError::Runtime(RequirementError::Version(_))) => "Version",
                Err(ArchiveError::Runtime(RequirementError::Module)) => "Module",
                _ => "accepted or another refusal",
            };
            assert_eq!(
                variant,
                expected,
                "a runtime identity that names no single runtime must be refused: {}",
                String::from_utf8_lossy(identity)
            );
        }
        assert!(
            matches!(
                decode(
                    &archive(&[("runtime.json", IDENTITY), ("application.json", b"{}")]),
                    UNBOUNDED
                ),
                Err(ArchiveError::Runtime(RequirementError::Ambiguous))
            ),
            "a package must name exactly one runtime"
        );
    }

    #[test]
    fn a_file_reports_the_time_its_package_entry_carries() {
        let files = application_files(&archive(&[("application.json", b"{}")]))
            .expect("a manifest-only package maps");
        assert_eq!(files.files()[0].modified_ns, MODIFIED_SECS * 1_000_000_000);
    }
}
