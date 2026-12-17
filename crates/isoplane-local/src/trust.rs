//! An authorized source produces a single immutable view for preparation
//! and restoration. These certificate files confer no signing authority.
#![forbid(unsafe_code)]

mod errors;
pub use errors::*;
#[cfg(test)]
mod tests;

use isoplane_sandbox::wasm_sandbox::{GuestFile, GuestFileSystem};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Where a guest finds the bundle.
const GUEST_PATH: &str = "/etc/ssl/certs/ca-certificates.crt";

const SHIPPED_PEM: &[u8] = include_bytes!("../../../trust/ca-bundle.pem");
const SHIPPED_MANIFEST: &str = include_str!("../../../trust/ca-bundle.manifest.json");
const SHIPPED_MANIFEST_NAME: &str = "trust/ca-bundle.manifest.json";

/// The earliest time a bundle without a manifest reports: 2000-01-01T00:00:00Z.
const MODIFIED_EPOCH_UNIX_SECS: u64 = 946_684_800;
/// The length of the range those times fall in: fifty years of 365 days.
const MODIFIED_SPAN_SECS: u64 = 50 * 365 * 86_400;

/// The fields the node reads from a manifest `trust/ingest-bundle.sh`
/// writes. The provenance fields the script also records are not read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
struct Manifest {
    /// SHA-256 of the bundle as fetched.
    bundle_sha256: String,
    certificate_count: u32,
    /// The header's Mozilla timestamp, verbatim.
    mozilla_as_of: String,
}

/// Each host can choose only its authorized source. The installed server
/// build does not contain the developer-machine adapter.
pub enum TrustInputs {
    Standalone {
        bundle: Option<PathBuf>,
        sha256: Option<String>,
    },
    #[cfg(any(test, feature = "development"))]
    Development { machine_roots: Option<PathBuf> },
}

#[derive(Debug, Clone)]
pub struct GuestTrust {
    file: GuestFile,
    sha256: [u8; 32],
}

impl GuestTrust {
    fn verified(pem: Vec<u8>, sha256: [u8; 32], published: Option<u64>) -> Self {
        Self {
            file: GuestFile {
                path: GUEST_PATH.into(),
                bytes: pem.into(),
                modified_ns: published.unwrap_or_else(|| content_modified_ns(&sha256)),
            },
            sha256,
        }
    }

    pub fn identity(&self) -> [u8; 32] {
        self.sha256
    }

    /// Clones share verified bytes. Neither host supplies the path or
    /// reconstructs a timestamp independently.
    pub fn files(&self) -> GuestFileSystem {
        GuestFileSystem::new(vec![self.file.clone()]).expect("one canonical certificate path")
    }
}

pub struct GuestTrustStore;

impl GuestTrustStore {
    pub fn load(input: TrustInputs) -> Result<GuestTrust, TrustError> {
        match input {
            TrustInputs::Standalone {
                bundle: None,
                sha256: None,
            } => Self::shipped(),
            TrustInputs::Standalone {
                bundle: Some(path),
                sha256: None,
            } => Err(OverrideError::Sha256Missing { path }.into()),
            TrustInputs::Standalone {
                bundle: None,
                sha256: Some(_),
            } => Err(OverrideError::BundleMissing.into()),
            TrustInputs::Standalone {
                bundle: Some(path),
                sha256: Some(sha256),
            } => Self::pinned(path, sha256),
            #[cfg(any(test, feature = "development"))]
            TrustInputs::Development {
                machine_roots: None,
            } => Self::shipped(),
            #[cfg(any(test, feature = "development"))]
            TrustInputs::Development {
                machine_roots: Some(path),
            } => Self::machine(path),
        }
    }

    fn shipped() -> Result<GuestTrust, TrustError> {
        let source = TrustSource::Shipped;
        let manifest = parse_manifest(SHIPPED_MANIFEST_NAME, SHIPPED_MANIFEST)?;
        let digest = Sha256::digest(SHIPPED_PEM).into();
        let published = manifest.verify(SHIPPED_MANIFEST_NAME, &source, &digest, SHIPPED_PEM)?;
        Ok(GuestTrust::verified(
            SHIPPED_PEM.to_vec(),
            digest,
            Some(published),
        ))
    }

    fn pinned(path: PathBuf, sha256: String) -> Result<GuestTrust, TrustError> {
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(OverrideError::Sha256Malformed { value: sha256 }.into());
        }
        let source = TrustSource::Operator(path.clone());
        let pem = read(&path)?;
        let digest = Sha256::digest(&pem).into();
        verify_digest(&source, "trust.sha256", &sha256, &digest)?;
        let manifest = path.with_extension("manifest.json");
        let published = match std::fs::read_to_string(&manifest) {
            Ok(text) => {
                let path = manifest.display().to_string();
                Some(parse_manifest(&path, &text)?.verify(&path, &source, &digest, &pem)?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                validate_certificates(&pem, &source)?;
                None
            }
            Err(error) => {
                return Err(TrustError::Unreadable {
                    path: manifest,
                    error: error.to_string(),
                })
            }
        };
        Ok(GuestTrust::verified(pem, digest, published))
    }

    #[cfg(any(test, feature = "development"))]
    fn machine(path: PathBuf) -> Result<GuestTrust, TrustError> {
        let shipped = Self::shipped()?;
        // Check the export separately so the shipped roots cannot mask
        // an empty override. Only the guest verifies peers.
        let mut pem = machine_roots(read(&path)?)?;
        if pem.is_empty() {
            return Ok(shipped);
        }
        if !pem.ends_with(b"\n") {
            pem.push(b'\n');
        }
        pem.extend_from_slice(&shipped.file.bytes);
        let digest = Sha256::digest(&pem).into();
        Ok(GuestTrust::verified(pem, digest, None))
    }
}

#[cfg(any(test, feature = "development"))]
const BEGIN_CERTIFICATE: &[u8] = b"-----BEGIN CERTIFICATE-----";
#[cfg(any(test, feature = "development"))]
const END_CERTIFICATE: &[u8] = b"-----END CERTIFICATE-----";

/// The export as written when each of its certificates parses, otherwise
/// only the entries that do. A machine's store can hold a root this host
/// cannot parse, and one such root must not cost the developer the rest.
#[cfg(any(test, feature = "development"))]
fn machine_roots(export: Vec<u8>) -> Result<Vec<u8>, TrustError> {
    let mut roots = rustls::RootCertStore::empty();
    let mut accepted = Vec::new();
    let mut entries = 0;
    let mut skipped = false;
    let mut rest = export.as_slice();
    while let Some(start) = find(rest, BEGIN_CERTIFICATE) {
        entries += 1;
        let body = &rest[start + BEGIN_CERTIFICATE.len()..];
        // An entry without an end marker runs to the next entry.
        let next = find(body, BEGIN_CERTIFICATE).unwrap_or(body.len());
        let end =
            find(&body[..next], END_CERTIFICATE).map_or(next, |end| end + END_CERTIFICATE.len());
        let entry = &rest[start..start + BEGIN_CERTIFICATE.len() + end];
        let parsed = CertificateDer::from_pem_slice(entry)
            .map_err(|error| error.to_string())
            .and_then(|certificate| roots.add(certificate).map_err(|error| error.to_string()));
        match parsed {
            Ok(()) => {
                accepted.extend_from_slice(entry);
                accepted.push(b'\n');
            }
            Err(error) => {
                skipped = true;
                tracing::warn!(entry = entries, %error, "skipped a machine root that cannot be parsed");
            }
        }
        rest = &body[end..];
    }
    if entries == 0 {
        return Err(CertificateError::NoCertificates {
            bundle: TrustSource::LocalDevelopment,
        }
        .into());
    }
    Ok(if skipped { accepted } else { export })
}

#[cfg(any(test, feature = "development"))]
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read(path: &Path) -> Result<Vec<u8>, TrustError> {
    std::fs::read(path).map_err(|error| TrustError::Unreadable {
        path: path.to_owned(),
        error: error.to_string(),
    })
}

fn verify_digest(
    source: &TrustSource,
    recorded_by: &str,
    expected: &str,
    digest: &[u8; 32],
) -> Result<(), TrustError> {
    let actual = hex::encode(digest);
    if !expected.eq_ignore_ascii_case(&actual) {
        return Err(TrustError::DigestMismatch {
            bundle: source.clone(),
            expected: expected.to_ascii_lowercase(),
            actual,
            recorded_by: recorded_by.into(),
        });
    }
    Ok(())
}

impl Manifest {
    fn verify(
        self,
        path: &str,
        source: &TrustSource,
        digest: &[u8; 32],
        pem: &[u8],
    ) -> Result<u64, TrustError> {
        verify_digest(source, path, &self.bundle_sha256, digest)?;
        let count = validate_certificates(pem, source)?;
        if count != self.certificate_count as usize {
            return Err(ManifestError::CountMismatch {
                path: path.into(),
                manifest: self.certificate_count,
                bundle: count,
            }
            .into());
        }
        parse_header_time(&self.mozilla_as_of)
            .and_then(|seconds| seconds.checked_mul(1_000_000_000))
            .ok_or_else(|| {
                ManifestError::MozillaAsOfMalformed {
                    path: path.into(),
                    value: self.mozilla_as_of,
                }
                .into()
            })
    }
}

fn parse_manifest(path: &str, text: &str) -> Result<Manifest, TrustError> {
    serde_json::from_str(text).map_err(|e| {
        ManifestError::ManifestMalformed {
            path: path.into(),
            error: e.to_string(),
        }
        .into()
    })
}

fn validate_certificates(pem: &[u8], source: &TrustSource) -> Result<usize, TrustError> {
    let mut roots = rustls::RootCertStore::empty();
    for (index, certificate) in CertificateDer::pem_slice_iter(pem).enumerate() {
        let certificate = certificate.map_err(|error| CertificateError::InvalidCertificate {
            bundle: source.clone(),
            entry: index + 1,
            error: error.to_string(),
        })?;
        roots
            .add(certificate)
            .map_err(|error| CertificateError::InvalidCertificate {
                bundle: source.clone(),
                entry: index + 1,
                error: error.to_string(),
            })?;
    }
    if roots.is_empty() {
        return Err(CertificateError::NoCertificates {
            bundle: source.clone(),
        }
        .into());
    }
    Ok(roots.len())
}

/// The timestamp a bundle's header carries, `Thu Aug 13 03:12:01 2026 GMT`,
/// to seconds since the Unix epoch.
fn parse_header_time(text: &str) -> Option<u64> {
    let time = httpdate::parse_http_date(text.strip_suffix(" GMT")?).ok()?;
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// Preserve the deterministic whole-second timestamp of undated content.
fn content_modified_ns(sha256: &[u8; 32]) -> u64 {
    let mut head = [0u8; 8];
    head.copy_from_slice(&sha256[..8]);
    let offset_secs = u64::from_be_bytes(head) % MODIFIED_SPAN_SECS;
    (MODIFIED_EPOCH_UNIX_SECS + offset_secs) * 1_000_000_000
}
