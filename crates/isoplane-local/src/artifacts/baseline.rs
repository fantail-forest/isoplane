//! Choose a single baseline source at the preparation boundary. A signed
//! release never has a path to the local compiler, including on a miss.
#[cfg(unix)]
use super::receipt::StoredBase;
use isoplane_providers::artifact_manager::ArtifactError;
#[cfg(feature = "development")]
use isoplane_runtime_build::administration::StorageLease;
#[cfg(unix)]
use isoplane_sandbox::wasm_sandbox::{BaselineRequest, PreparedIdentity};
use isoplane_sandbox::wasm_sandbox::{ImageMismatch, PreparedError, RuntimeImage, WasmSandbox};
#[cfg(unix)]
use std::path::PathBuf;
use std::{io, sync::Arc};

/// The runtime image owns both its storage and the shared creation lock.
pub type BaselineLease = isoplane_providers::artifact_manager::BaselineLease<RuntimeImage>;

#[derive(Clone)]
enum Location {
    #[cfg(unix)]
    Installation {
        registry: PathBuf,
        provision: super::RuntimeProvision,
    },
    #[cfg(feature = "development")]
    Project(Arc<StorageLease>),
}

/// Build authority. Activation never receives a compiler or a cache miss path.
#[derive(Clone)]
pub(super) struct LocalBaselineCache {
    engine: Arc<WasmSandbox>,
    location: Location,
}

/// A storage fault in an existing image is never a cache miss.
pub(super) fn read_error(error: PreparedError) -> ArtifactError {
    match error {
        PreparedError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
            ArtifactError::Missing
        }
        PreparedError::Incompatible(ImageMismatch::Profile(_)) => ArtifactError::Incompatible,
        _ => ArtifactError::Corrupt,
    }
}

pub(super) fn write_error(error: PreparedError) -> ArtifactError {
    match error {
        PreparedError::Io { .. } => ArtifactError::Storage,
        other => read_error(other),
    }
}

pub(super) fn storage(_: io::Error) -> ArtifactError {
    ArtifactError::Storage
}

/// The tuple also keys the project runtime retention lease.
#[cfg(unix)]
pub(super) fn name(identity: &PreparedIdentity) -> String {
    format!("baseline-{}", hex::encode(identity.digest()))
}

impl LocalBaselineCache {
    /// # Safety
    /// The installation must be operator-controlled. Only trusted local
    /// builders or the verified release writer may populate the registry.
    #[cfg(unix)]
    pub(super) unsafe fn installed(
        engine: Arc<WasmSandbox>,
        registry: &std::path::Path,
        provision: super::RuntimeProvision,
    ) -> Result<Self, ArtifactError> {
        crate::protected::directory(registry).map_err(|_| ArtifactError::Denied)?;
        Ok(Self {
            engine,
            location: Location::Installation {
                registry: registry.to_owned(),
                provision,
            },
        })
    }

    /// # Safety
    /// The private project cache must contain only output from this host's
    /// runtime compiler. Retention protects this entry through every mapping.
    #[cfg(feature = "development")]
    unsafe fn project(engine: Arc<WasmSandbox>, lease: Arc<StorageLease>) -> Self {
        Self {
            engine,
            location: Location::Project(lease),
        }
    }

    /// A release must already exist and pass verification. Only a local
    /// cache can call the creator under a per-identity lock. Only an
    /// installation returns a durable identity alongside the mapping.
    #[cfg(unix)]
    pub(super) async fn acquire(
        &self,
        request: BaselineRequest,
    ) -> Result<(BaselineLease, Option<StoredBase>), ArtifactError> {
        match &self.location {
            Location::Installation {
                registry,
                provision: super::RuntimeProvision::Released(policy),
            } => super::release::InstalledRelease::at(registry, policy.clone())
                .acquire(self.engine.clone(), request)
                .await
                .map(|(lease, source)| (lease, Some(source))),
            #[cfg(feature = "local-build")]
            Location::Installation {
                provision: super::RuntimeProvision::Local(_),
                ..
            } => {
                let lease = self.acquire_with_diagnostics(request).await?;
                let image = lease.image.restored();
                let stored = StoredBase {
                    key: image.prepared_identity().digest(),
                    release: None,
                    digest: image.manifest_sha256()?,
                    image: image.identity().0,
                };
                Ok((lease, Some(stored)))
            }
            #[cfg(feature = "development")]
            Location::Project(_) => Ok((self.acquire_with_diagnostics(request).await?, None)),
        }
    }
}

#[cfg(any(feature = "local-build", feature = "development"))]
mod creation;
#[cfg(feature = "development")]
mod projects;
#[cfg(feature = "development")]
pub use projects::ProjectBaselines;
