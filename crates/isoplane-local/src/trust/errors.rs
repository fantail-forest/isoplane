use std::path::PathBuf;
use thiserror::Error;

/// Which bundle a node serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustSource {
    Shipped,
    Operator(PathBuf),
    /// A developer machine's own roots, followed by the shipped ones.
    LocalDevelopment,
}

impl std::fmt::Display for TrustSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrustSource::Shipped => write!(f, "shipped with this build (trust/ca-bundle.pem)"),
            TrustSource::Operator(path) => write!(f, "`{}` (trust.bundle)", path.display()),
            TrustSource::LocalDevelopment => {
                write!(f, "this machine's trusted roots and the shipped bundle")
            }
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TrustError {
    #[error(transparent)]
    Denied(#[from] OverrideError),
    #[error("trust bundle `{path}` cannot be read: {error}")]
    Unreadable { path: PathBuf, error: String },
    #[error(
        "trust bundle {bundle} hashes to sha256 {actual}, but {recorded_by} records {expected}: \
         refusing to serve bytes that are not the ones recorded"
    )]
    DigestMismatch {
        bundle: TrustSource,
        expected: String,
        actual: String,
        recorded_by: String,
    },

    #[error(transparent)]
    InvalidBundle(#[from] CertificateError),
    #[error(transparent)]
    InvalidManifest(#[from] ManifestError),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OverrideError {
    #[error(
        "trust.bundle = `{path}` is set without trust.sha256: an operator bundle is served \
         only with the hash it must match"
    )]
    Sha256Missing { path: PathBuf },
    #[error(
        "trust.sha256 is set without trust.bundle: the shipped bundle is checked against its \
         own manifest, so there is nothing for this hash to check"
    )]
    BundleMissing,
    #[error("trust.sha256 `{value}` is not 64 hexadecimal characters")]
    Sha256Malformed { value: String },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CertificateError {
    #[error("trust bundle {bundle} contains an invalid certificate at entry {entry}: {error}")]
    InvalidCertificate {
        bundle: TrustSource,
        entry: usize,
        error: String,
    },
    #[error("trust bundle {bundle} contains no certificates")]
    NoCertificates { bundle: TrustSource },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("trust manifest {path} is malformed: {error}")]
    ManifestMalformed { path: String, error: String },
    #[error(
        "trust manifest {path} records {manifest} certificates but the bundle holds {bundle}: \
         the manifest does not describe this bundle"
    )]
    CountMismatch {
        path: String,
        manifest: u32,
        bundle: usize,
    },
    #[error(
        "trust manifest {path} has mozilla_as_of `{value}`, which is not a timestamp of the form \
         `Thu Aug 13 03:12:01 2026 GMT`"
    )]
    MozillaAsOfMalformed { path: String, value: String },
}
