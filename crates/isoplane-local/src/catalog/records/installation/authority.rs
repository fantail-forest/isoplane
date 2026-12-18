//! Installation identity, exclusive ownership and serialized access to
//! selection and artifact names. A checked path alone grants no authority.
use super::*;
use std::fs::File;
use std::sync::OnceLock;

/// Exclusive right to bind the operator socket in this installation.
pub struct DaemonLease {
    held: Lock,
    records: DeploymentRecords,
}

/// The operator endpoint is valid only while the associated lock is held.
pub struct OperatorDirectory<'a> {
    held: &'a Lock,
    records: &'a DeploymentRecords,
}

impl OperatorDirectory<'_> {
    /// Recheck both the lock and installation before lending the root path and duplicating
    /// the directory handle.
    pub fn open(&self) -> std::io::Result<(&Path, File)> {
        self.held.verify().map_err(std::io::Error::other)?;
        self.records.verify().map_err(std::io::Error::other)?;
        let root = &self.records.0.root;
        Ok((root.path(), root.handle().map_err(std::io::Error::other)?))
    }
}

impl DaemonLease {
    /// Borrow the control endpoint for the lifetime of daemon ownership.
    pub fn operator(&self) -> OperatorDirectory<'_> {
        OperatorDirectory {
            held: &self.held,
            records: &self.records,
        }
    }

    pub(super) fn authorizes(&self, records: &DeploymentRecords) -> bool {
        self.records.same_installation(records) && self.held.verify().is_ok()
    }
}

impl DeploymentLock {
    /// Borrow the control endpoint under the deployment lock.
    pub fn operator(&self) -> OperatorDirectory<'_> {
        OperatorDirectory {
            held: &self.held,
            records: &self.records,
        }
    }

    pub(crate) fn verify(&self) -> Result<&DeploymentRecords, RecordError> {
        self.held.verify()?;
        self.records.verify()?;
        Ok(&self.records)
    }

    pub(crate) fn registry(&self) -> &Directory {
        self.records.artifacts()
    }

    /// The compiler cache is local to the installation that owns this lock.
    #[cfg(feature = "local-build")]
    pub(crate) fn compiler_directory(&self) -> Result<PathBuf, RecordError> {
        let installation = self.verify()?;
        Ok(installation.0.root.path().join("artifacts"))
    }
}

fn own(directory: &Directory, name: &str, mode: LockMode) -> Result<Lock, RecordError> {
    Lock::acquire(directory, name, mode)?
        .ok_or_else(|| RecordError::Busy(directory.path().join(name).display().to_string()))
}

pub(crate) struct Transaction<'a> {
    records: &'a DeploymentRecords,
    file: Lock,
    _local: parking_lot::MutexGuard<'static, ()>,
}

impl Transaction<'_> {
    /// Use the installation that holds the transaction. A caller
    /// cannot acquire a pin from another installation through it.
    pub(crate) fn records(&self) -> Result<&DeploymentRecords, RecordError> {
        self.verify(self.records)?;
        Ok(self.records)
    }

    pub(crate) fn verify(&self, records: &DeploymentRecords) -> Result<(), RecordError> {
        if !self.records.same_installation(records) {
            return Err(RecordError::Identity("installation".into()));
        }
        self.file.verify()?;
        records.verify()
    }
}

impl DeploymentRecords {
    pub(crate) fn registry(&self) -> &Path {
        self.artifacts().path()
    }

    pub(crate) fn artifacts(&self) -> &Directory {
        &self.0.registry
    }

    pub fn verifier(&self) -> SelectionVerifier {
        self.0.authority.verifier()
    }

    pub fn open(path: &Path) -> Result<Self, RecordError> {
        let root = Directory::create(path)?;
        let selected = root.child("selected", true)?;
        let registry = root.child("registry", true)?;
        let records = Self(Installation {
            root,
            selected,
            registry,
            authority: Arc::new(SelectionAuthority::issue()),
        });
        records.verify()?;
        Ok(records)
    }

    fn verify(&self) -> Result<(), RecordError> {
        self.0.selected.verify()?;
        self.0.registry.verify()?;
        Ok(())
    }

    pub fn daemon(&self) -> Result<DaemonLease, RecordError> {
        self.verify()?;
        let held = own(&self.0.root, "daemon.lock", LockMode::Try)?;
        self.verify()?;
        Ok(DaemonLease {
            held,
            records: self.clone(),
        })
    }

    pub fn deployment(&self) -> Result<DeploymentLock, RecordError> {
        self.verify()?;
        let held = own(&self.0.root, "deploy.lock", LockMode::Try)?;
        self.verify()?;
        Ok(DeploymentLock {
            held,
            records: self.clone(),
            staged: OnceLock::new(),
        })
    }

    pub(crate) fn transaction(&self) -> Result<Transaction<'_>, RecordError> {
        static LOCAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let local = LOCAL.lock();
        self.verify()?;
        let file = own(self.artifacts(), "store.lock", LockMode::Wait)?;
        self.verify()?;
        Ok(Transaction {
            records: self,
            file,
            _local: local,
        })
    }
}
