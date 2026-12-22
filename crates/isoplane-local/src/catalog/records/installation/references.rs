//! The collector receives a durable view of one installation while its
//! selection writers are excluded. It cannot open or change a record.
use super::{DeploymentLock, DeploymentRecords, Lock, RecordError, Transaction};
use crate::{artifacts::ArtifactLocator, protected::Directory};
use std::collections::HashSet;

pub(crate) struct DurableReferences<'a> {
    transaction: Transaction<'a>,
    registry: &'a Directory,
    selected: HashSet<ArtifactLocator>,
    producer: Option<&'a Lock>,
}

impl DeploymentLock {
    /// A complete sweep retains deployment exclusion as well as the
    /// selection transaction. Recheck both before each removal.
    pub(crate) fn durable_references(&self) -> Result<DurableReferences<'_>, RecordError> {
        self.verify()?.references(Some(&self.held))
    }
}

impl DeploymentRecords {
    /// A reader can recheck its own retired object during a deployment.
    pub(crate) fn retired_references(&self) -> Result<DurableReferences<'_>, RecordError> {
        self.references(None)
    }

    fn references<'a>(
        &'a self,
        producer: Option<&'a Lock>,
    ) -> Result<DurableReferences<'a>, RecordError> {
        let transaction = self.transaction()?;
        let selected = transaction.durable_keys()?;
        Ok(DurableReferences {
            transaction,
            registry: self.artifacts(),
            selected,
            producer,
        })
    }
}

impl Transaction<'_> {
    /// A scan is valid only while its publication lock is held. No
    /// metadata or artifact is modified by this read.
    fn durable_keys(&self) -> Result<HashSet<ArtifactLocator>, RecordError> {
        let records = self.records()?;
        records.flush_selections()?;
        let mut keys = HashSet::new();
        let mut owner = None;
        for path in records.0.selected.entries()? {
            if !path.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let selection = records.read(&path)?;
            let app = &selection.receipt.policy().name;
            let receipt = &selection.receipt;
            if owner
                .as_ref()
                .is_some_and(|expected| expected != &selection.owner)
                || !keys.insert(receipt.locator().clone())
            {
                return Err(RecordError::Identity(app.clone()));
            }
            owner = Some(selection.owner);
        }
        self.verify(records)?;
        Ok(keys)
    }
}

impl DurableReferences<'_> {
    /// The registry belongs to the same installation as the checked selections.
    pub(crate) fn registry(&self) -> &Directory {
        self.registry
    }

    pub(crate) fn contains(&self, key: &ArtifactLocator) -> bool {
        self.selected.contains(key)
    }

    /// Verify the entire selection view again after acquiring the lease.
    /// Any change defers removal, even if a different application changed.
    pub(crate) fn remains_unselected(&self, key: &ArtifactLocator) -> Result<bool, RecordError> {
        if let Some(lock) = self.producer {
            lock.verify()?;
        }
        let current = self.transaction.durable_keys()?;
        Ok(current == self.selected && !current.contains(key))
    }
}
