//! Remove unreferenced application artifacts within a scoped pass.
//! Only a full sweep can reclaim a crash before marker creation.
use super::{CollectionScope, Trigger};
use crate::artifacts::{ArtifactLease, ArtifactLocator};
use crate::{
    catalog::{record_io, RecordError},
    protected::PrivateFileError,
};

pub(super) struct ArtifactCollection;

/// The outcome of one removal pass. Selected artifacts and paths already absent do not
/// contribute to the counts. Cleanup never changes the outcome of selection.
#[derive(Debug, Default)]
pub struct CollectionReport {
    /// Unreferenced application directories removed under exclusive leases.
    pub removed: usize,
    /// Candidates still held by a live lease or no longer matching the original
    /// observation.
    pub deferred: usize,
    /// Individual removals to revisit on a subsequent pass.
    pub failed: usize,
    /// A failure to obtain durable references or enumerate candidates stopped the pass.
    pub scan_fault: Option<RecordError>,
}

impl CollectionReport {
    fn report(self) -> Self {
        if let Some(error) = &self.scan_fault {
            tracing::warn!(%error,"artifact scan could not confirm durable selections");
        }
        if self.failed != 0 {
            tracing::warn!(
                failed = self.failed,
                "artifact removals require another pass"
            );
        }
        tracing::debug!(
            removed = self.removed,
            deferred = self.deferred,
            "artifact collection finished"
        );
        self
    }

    #[cfg(test)]
    pub(crate) fn checked(mut self) -> Result<Self, RecordError> {
        match self.scan_fault.take() {
            Some(error) => Err(error),
            None => Ok(self),
        }
    }
}

enum Removal {
    Removed,
    Deferred,
    Absent,
}

impl ArtifactCollection {
    pub(super) fn collect(scope: Result<CollectionScope<'_>, RecordError>) -> CollectionReport {
        let mut report = CollectionReport::default();
        if let Err(error) = scope.and_then(|scope| Self::scan(&scope, &mut report)) {
            report.scan_fault = Some(error);
        }
        report.report()
    }

    fn scan(scope: &CollectionScope<'_>, report: &mut CollectionReport) -> Result<(), RecordError> {
        let candidates = match scope.trigger {
            Trigger::LastReader(key, _) => vec![key.clone()],
            Trigger::Publication => scope
                .references
                .registry()
                .entries()?
                .iter()
                .filter_map(|path| path.file_name()?.to_str()?.to_owned().try_into().ok())
                .collect(),
        };
        for key in candidates {
            if scope.references.contains(&key) {
                continue;
            }
            match Self::remove(scope, &key) {
                Ok(Removal::Removed) => report.removed += 1,
                Ok(Removal::Deferred) => report.deferred += 1,
                Ok(Removal::Absent) => {}
                Err(error) => {
                    tracing::warn!(%error,"could not remove application artifact");
                    report.failed += 1;
                }
            }
        }
        Ok(())
    }

    fn remove(scope: &CollectionScope<'_>, key: &ArtifactLocator) -> Result<Removal, RecordError> {
        let registry = scope.references.registry();
        let directory = match registry.child(key.as_str(), false) {
            Ok(directory) => directory,
            Err(PrivateFileError::Missing(_)) => return Ok(Removal::Absent),
            Err(error) => return Err(error.into()),
        };
        if let Trigger::LastReader(_, id) = scope.trigger {
            if directory.id() != id {
                return Ok(Removal::Deferred);
            }
        }
        let lease = match ArtifactLease::existing(directory.clone()) {
            Ok(Some(lease)) => lease,
            Ok(None) => return Ok(Removal::Deferred),
            // Only a full recovery pass with producer and allocation
            // exclusion can claim a crash before marker creation.
            Err(PrivateFileError::Missing(_)) if matches!(scope.trigger, Trigger::Publication) => {
                directory.verify()?;
                ArtifactLease::reserve(directory)?
            }
            Err(error) => return Err(error.into()),
        };
        if !scope.references.remains_unselected(key)? {
            return Ok(Removal::Deferred);
        }
        lease.verify()?;
        let path = lease.directory();
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(Removal::Removed),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Removal::Absent),
            Err(e) => Err(record_io("removing retired artifact", path, e)),
        }
    }
}
