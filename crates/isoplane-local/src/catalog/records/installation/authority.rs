//! Installation identity, exclusive ownership and serialized access to
//! selection and artifact names. A checked path alone grants no authority.
use super::*;
use std::sync::OnceLock;

/// Exclusive right to bind the operator socket in this installation.
pub struct DaemonLease {
    held: Lock,
    records: DeploymentRecords,
}

/// A socket address borrowed from the current daemon or deployment lock.
pub struct OperatorEndpoint<'a> {
    held: &'a Lock,
    records: &'a DeploymentRecords,
    address: PathBuf,
}

impl<'a> OperatorEndpoint<'a> {
    fn new(held: &'a Lock, records: &'a DeploymentRecords) -> Self {
        Self {
            held,
            records,
            address: records.0.root.socket_path("deploy.sock"),
        }
    }

    /// Check installation ownership again before each bind, retry or cleanup.
    pub fn path(&self) -> std::io::Result<&Path> {
        self.held.verify().map_err(std::io::Error::other)?;
        self.records.verify().map_err(std::io::Error::other)?;
        Ok(&self.address)
    }
}

impl DaemonLease {
    /// Borrow the control endpoint for the lifetime of daemon ownership.
    pub fn operator(&self) -> OperatorEndpoint<'_> {
        OperatorEndpoint::new(&self.held, &self.records)
    }

    pub(super) fn authorizes(&self, records: &DeploymentRecords) -> bool {
        self.records.same_installation(records) && self.held.verify().is_ok()
    }
}

impl DeploymentLock {
    /// Borrow the control endpoint under the deployment lock.
    pub fn operator(&self) -> OperatorEndpoint<'_> {
        OperatorEndpoint::new(&self.held, &self.records)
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

pub(crate) struct Transaction<'a> {
    records: &'a DeploymentRecords,
    file: Lock,
    _local: parking_lot::MutexGuard<'static, ()>,
}

impl Transaction<'_> {
    /// Return only a receipt belonging to this application and owner.
    pub(super) fn current(&self, owner: &str, app: &str) -> Result<DeploymentReceipt, RecordError> {
        self.existing(owner, app)?
            .complete()
            .ok_or_else(|| RecordError::Redeploy(app.to_owned()))
    }

    /// A matching, well-formed selection can be replaced even when the
    /// installed code predates the binding required for activation.
    pub(super) fn existing(&self, owner: &str, app: &str) -> Result<RecordedReceipt, RecordError> {
        let path = self.records.path(app);
        let selection = match self.read(&path, Some(owner)) {
            Err(RecordError::Protection(protected::PrivateFileError::Missing(file)))
                if file == path =>
            {
                return Err(RecordError::Missing(app.to_owned()));
            }
            result => result?,
        };
        if selection.receipt.revision().app != app {
            return Err(RecordError::Identity(app.to_owned()));
        }
        Ok(selection.receipt)
    }

    /// Startup supplies its owner. Collection learns it from the first
    /// selection. Both must see a complete inventory for a single owner.
    pub(super) fn visit_selections(
        &self,
        owner: Option<&str>,
        mut visit: impl FnMut(PathBuf, RecordedReceipt) -> Result<(), RecordError>,
    ) -> Result<(), RecordError> {
        let mut observed = None;
        for path in self.records.0.selected.entries()? {
            if path
                .extension()
                .is_some_and(|ext| ext == SELECTION_EXTENSION)
            {
                let selection = self.read(&path, owner.or(observed.as_deref()))?;
                observed = Some(selection.owner);
                visit(path, selection.receipt)?;
            }
        }
        Ok(())
    }

    fn read(
        &self,
        path: &Path,
        owner: Option<&str>,
    ) -> Result<Selection<RecordedReceipt>, RecordError> {
        let bytes = self
            .records
            .0
            .selected
            .read(path, MAX_SELECTION_BYTES + 1)?;
        if bytes.len() > MAX_SELECTION_BYTES {
            return Err(RecordError::TooLarge(path.to_owned()));
        }
        let selection: Selection<RecordedReceipt> =
            serde_json::from_slice(&bytes).map_err(|source| RecordError::Record {
                path: path.to_owned(),
                source,
            })?;
        let revision = selection.receipt.revision();
        if owner.is_some_and(|expected| selection.owner != expected) {
            return Err(RecordError::Identity(revision.app));
        }
        self.records.validate(&selection.owner, revision, path)?;
        Ok(selection)
    }

    /// Use the installation that holds the transaction. A caller
    /// cannot acquire a pin from another installation through it.
    pub(super) fn records(&self) -> Result<&DeploymentRecords, RecordError> {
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

    fn lock(&self, directory: &Directory, name: &str, mode: LockMode) -> Result<Lock, RecordError> {
        self.verify()?;
        let held = Lock::acquire(directory, name, mode)?
            .ok_or_else(|| RecordError::Busy(directory.path().join(name).display().to_string()))?;
        self.verify()?;
        Ok(held)
    }

    pub fn daemon(&self) -> Result<DaemonLease, RecordError> {
        let held = self.lock(&self.0.root, "daemon.lock", LockMode::Try)?;
        Ok(DaemonLease {
            held,
            records: self.clone(),
        })
    }

    pub fn deployment(&self) -> Result<DeploymentLock, RecordError> {
        let held = self.lock(&self.0.root, "deploy.lock", LockMode::Try)?;
        Ok(DeploymentLock {
            held,
            records: self.clone(),
            staged: OnceLock::new(),
        })
    }

    pub(crate) fn transaction(&self) -> Result<Transaction<'_>, RecordError> {
        static LOCAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let local = LOCAL.lock();
        let file = self.lock(self.artifacts(), "store.lock", LockMode::Wait)?;
        Ok(Transaction {
            records: self,
            file,
            _local: local,
        })
    }
}
