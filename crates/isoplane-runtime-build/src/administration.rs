//! Local cache commands, separate from credentials for a deployment or
//! for loading a native artifact.
use crate::compilation_cache::{
    CacheError, CacheInventory, ClearReport, CompilationCache, ProjectCompiler,
};
use std::path::{Component, Path};

#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::{DebugModule, ModuleInput, ModuleProfile, WasmSandbox};

#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("the runtime cache directory must be an absolute path")]
    InvalidRoot,
    #[error("the selected directory is not a private compiler cache")]
    Denied,
    #[cfg(feature = "local-debug")]
    #[error("runtime module, SDK version or host ABI does not match the supplied SDK identity")]
    InvalidRuntime,
    #[cfg(feature = "local-debug")]
    #[error("runtime preparation: {0}")]
    Preparation(#[source] crate::baseline::BaselineBuildError),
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

/// A read or clear command holds only an inventory handle.
pub struct Administrator {
    cache: CompilationCache<()>,
}

/// Bound to one host-selected root for the lifetime of the command.
pub struct CacheAdministration<C = Administrator> {
    access: C,
}

impl CacheAdministration {
    pub fn at(root: &Path) -> Result<Self, AdminError> {
        if !root.is_absolute()
            || root.parent().is_none()
            || root.components().any(|part| part == Component::ParentDir)
        {
            return Err(AdminError::InvalidRoot);
        }
        Ok(Self {
            access: Administrator {
                cache: CompilationCache::for_administration(root.into()),
            },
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
    ) -> Result<CacheAdministration<ProjectCompiler>, AdminError> {
        // SAFETY: the caller guarantees compiler-only storage.
        let access = unsafe { self.access.cache.compiler(library) }?;
        Ok(CacheAdministration { access })
    }

    pub fn inventory(&self) -> Result<CacheInventory, AdminError> {
        self.access.cache.inventory().map_err(Into::into)
    }

    pub fn clear(&self) -> Result<ClearReport, AdminError> {
        self.access.cache.clear().map_err(Into::into)
    }
}

impl CacheAdministration<ProjectCompiler> {
    /// Transfer the project cache to the provider building the ordinary baseline.
    pub fn into_compiler(self) -> ProjectCompiler {
        self.access
    }

    /// Consume the project compiler for one debug attachment. Priming and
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
        let output = crate::baseline::BaselinePreparation::for_development(&self.access)
            .debug(profile, source)?;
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
        pair: crate::baseline::RuntimePair<impl crate::baseline::RuntimeBaselines>,
    ) -> Result<crate::baseline::RuntimePreparation, AdminError> {
        use crate::baseline::{BaselineBuildError, BaselinePreparation};
        let source = &pair.ordinary.source;
        if !pair.identity.supports_host()
            || source.policy.runtime.shared_runtime_sdk_version()
                != Some(pair.identity.sdk_version.as_str())
            || !pair.identity.matches(source.module.wasm())
        {
            return Err(AdminError::InvalidRuntime);
        }
        BaselinePreparation::for_development(&self.access)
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
