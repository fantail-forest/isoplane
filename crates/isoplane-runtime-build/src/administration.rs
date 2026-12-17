//! Local cache commands, separate from credentials for a deployment or
//! for loading a native artifact.
use crate::compilation_cache::{
    Administrator, CacheError, CacheInventory, ClearReport, CompilationCache,
};
use std::path::{Component, Path};

#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("the runtime cache directory must be an absolute path")]
    InvalidRoot,
    #[error("the selected directory is not a private compiler cache")]
    Denied,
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

/// Bound to one host-selected root for the lifetime of the command.
pub struct CacheAdministration {
    cache: CompilationCache<Administrator>,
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
            cache: CompilationCache::for_administration(root.into()),
        })
    }

    pub fn inventory(&self) -> Result<CacheInventory, AdminError> {
        self.cache.inventory().map_err(Into::into)
    }

    pub fn clear(&self) -> Result<ClearReport, AdminError> {
        self.cache.clear().map_err(Into::into)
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
