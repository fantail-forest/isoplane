//! Local cache commands, separate from credentials for a deployment or
//! for loading a native artifact.
pub use crate::compilation_cache::{
    retention::{CacheBytes, Entry, Error as StorageError, RemovalFailure, StorageLease},
    CacheInventory, ClearReport, HostLibrary,
};
use crate::{
    baseline::{BaselineBuildError, BaselinePreparation, RuntimeBaselines},
    compilation_cache::{CacheError, CompilationCache},
};
use isoplane_providers::artifact_manager::BaselineLease;
use isoplane_sandbox::wasm_sandbox::{BaselineRequest, RuntimeImage};
use std::path::{Component, Path};

#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::{DebugModule, ModuleInput, ModuleProfile, WasmSandbox};

/// Failure to inspect, clear or prime a development cache.
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    /// The path must be absolute, below a filesystem root and free of parent components.
    #[error("the runtime cache directory must be an absolute path")]
    InvalidRoot,
    /// The path or its contents cannot be used as a compiler cache.
    #[error("the selected directory is not a private compiler cache")]
    Denied,
    /// The SDK identity or the runtime module failed validation.
    #[cfg(feature = "local-debug")]
    #[error("runtime module, SDK version or host ABI does not match the supplied SDK identity")]
    InvalidRuntime,
    /// A validated runtime could not be built.
    #[cfg(feature = "local-debug")]
    #[error("runtime preparation: {0}")]
    Preparation(#[source] crate::baseline::BaselineBuildError),
    /// An operation on the cache failed.
    #[error("runtime cache operation failed: {0}")]
    Io(#[source] CacheError),
}

impl From<CacheError> for AdminError {
    fn from(error: CacheError) -> Self {
        match error {
            CacheError::Corrupt(_) | CacheError::Incompatible => Self::Denied,
            other => Self::Io(other),
        }
    }
}

/// Bound to one host-selected root. Inventory commands cannot compile.
/// Binding the native library consumes the administrator's clear authority.
pub struct CacheAdministration<Scope = std::path::PathBuf> {
    cache: CompilationCache<Scope>,
}

impl CacheAdministration {
    /// Select a root without creating storage. An inventory or clear operation checks
    /// existing directory contents before use.
    pub fn at(root: &Path) -> Result<Self, AdminError> {
        if !root.is_absolute()
            || root.parent().is_none()
            || root.components().any(|part| part == Component::ParentDir)
        {
            return Err(AdminError::InvalidRoot);
        }
        Ok(Self {
            cache: CompilationCache::for_administration(root.into()),
        })
    }

    /// Authorize building native code separately from listing or clearing.
    ///
    /// # Safety
    /// The absolute root must be selected by the host, independently of
    /// project inputs. Only this user's trusted compiler may write entries.
    pub unsafe fn for_development(
        self,
        library: &Path,
    ) -> Result<CacheAdministration<HostLibrary>, AdminError> {
        // SAFETY: the caller guarantees compiler-only storage.
        let cache = unsafe { self.cache.bind_library(library) }?;
        Ok(CacheAdministration { cache })
    }

    /// Snapshot the current cache budget and entries. An absent directory yields an empty
    /// inventory.
    pub fn inventory(&self) -> Result<CacheInventory, AdminError> {
        self.cache.inventory().map_err(Into::into)
    }

    /// Attempt to remove each entry and return an inventory of what remains. Inspect the
    /// report for individual removal failures.
    pub fn clear(&self) -> Result<ClearReport, AdminError> {
        self.cache.clear().map_err(Into::into)
    }
}

impl CacheAdministration<HostLibrary> {
    /// Acquire just the ordinary runtime for a session. Use the same
    /// provider binding and compiler key as explicit cache priming.
    pub async fn prepare_baseline(
        &self,
        request: BaselineRequest,
        baselines: &impl RuntimeBaselines,
    ) -> Result<BaselineLease<RuntimeImage>, BaselineBuildError> {
        BaselinePreparation::acquire(&self.cache, request, baselines).await
    }

    /// Consume the development cache for one debug attachment. Priming and
    /// attachment admit the same portable bytes under the debug profile.
    /// Only validated code leaves this call. No application state is cached.
    #[cfg(feature = "local-debug")]
    pub fn prepare_debug(
        self,
        source: ModuleInput,
        sandbox: std::sync::Arc<WasmSandbox>,
        module: ModuleProfile,
    ) -> Result<DebugModule, crate::baseline::BaselineBuildError> {
        let profile = crate::runtime_validation::BuildProfile {
            engine: sandbox,
            module,
        };
        let output = BaselinePreparation::for_library(self.cache).debug(profile, source)?;
        tracing::info!(
            compiled = output.compilation.compiled(),
            "local debug runtime compilation ready"
        );
        Ok(output.module)
    }

    /// Check the SDK before acquiring a build lease. Ordinary and debug
    /// compilation have separate identities and independent hit reports.
    #[cfg(feature = "local-debug")]
    pub async fn prepare_runtime(
        &self,
        pair: crate::baseline::RuntimePair<impl RuntimeBaselines>,
    ) -> Result<crate::baseline::RuntimePreparation, AdminError> {
        crate::runtime_validation::RuntimeValidation::check_sdk(
            &pair.identity,
            &pair.ordinary.source,
        )
        .map_err(|_| AdminError::InvalidRuntime)?;
        BaselinePreparation::for_library(self.cache.clone())
            .prime(pair)
            .await
            .map_err(|error| match error {
                BaselineBuildError::Validation(_) => AdminError::InvalidRuntime,
                error => AdminError::Preparation(error),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compilation_cache::retention::{Retention, StorageKey, RUNTIME_CACHE_BYTES};
    use std::fs;

    #[test]
    fn an_empty_or_foreign_root_cannot_be_adopted_by_inventory_or_clear() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtimes");
        let admin = CacheAdministration::at(&path).unwrap();
        assert!(admin.inventory().unwrap().entries.is_empty());
        assert_eq!(admin.clear().unwrap().removed_bytes, 0);
        assert!(!path.exists());
        fs::create_dir(&path).unwrap();
        let customer = path.join("a".repeat(64));
        fs::create_dir(&customer).unwrap();
        fs::write(customer.join(".lease"), []).unwrap();
        fs::write(customer.join("work"), b"customer data").unwrap();
        assert!(matches!(admin.clear(), Err(AdminError::Denied)));
        assert!(matches!(admin.inventory(), Err(AdminError::Denied)));
        assert!(!path.join(".storage.lock").exists());
        assert_eq!(fs::read(customer.join("work")).unwrap(), b"customer data");
    }

    #[test]
    fn clear_counts_only_owned_bytes_and_preserves_other_lease_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtimes");
        let admin = CacheAdministration::at(&path).unwrap();
        let storage = Retention::new(path.clone(), RUNTIME_CACHE_BYTES).unwrap();
        let lease = storage.lease(StorageKey([7; 32])).unwrap();
        fs::write(lease.directory().join("code"), b"12345").unwrap();
        drop(lease);
        let customer = path.join("customer");
        fs::create_dir(&customer).unwrap();
        fs::write(customer.join(".lease"), b"retain").unwrap();
        assert_eq!(admin.inventory().unwrap().entries.len(), 1);
        let report = admin.clear().unwrap();
        assert!(report.remaining.entries.is_empty());
        assert_eq!(report.removed_bytes, 5);
        assert_eq!(admin.clear().unwrap().removed_bytes, 0);
        assert_eq!(fs::read(customer.join(".lease")).unwrap(), b"retain");
    }
}
