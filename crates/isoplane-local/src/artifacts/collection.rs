//! Reclaim unreferenced application directories. A full pass requires
//! deployment exclusion. The last reader may revisit only its own object,
//! so it cannot interfere with an in-flight socket handoff.
use super::{ArtifactLease, ArtifactLocator, LocalArtifactStore};
use crate::{
    catalog::{record_io, DeploymentLock, DeploymentRecords, RecordError, Transaction},
    protected::{FileId, PrivateFileError},
};
use std::collections::HashSet;

pub struct ArtifactCollection;

#[derive(Debug, Default)]
pub struct CollectionReport {
    pub removed: usize,
    pub deferred: usize,
    pub failed: usize,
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

struct CollectionScope<'a> {
    records: &'a DeploymentRecords,
    guard: Transaction<'a>,
    selected: HashSet<String>,
    trigger: Trigger<'a>,
}

enum Trigger<'a> {
    Publication(&'a DeploymentLock),
    LastReader(&'a ArtifactLocator, FileId),
}

impl LocalArtifactStore {
    /// Collect only while holding exclusive deployment authority.
    pub fn collect(producer: &DeploymentLock) -> CollectionReport {
        let report = match producer.verify() {
            Ok(records) => ArtifactCollection::collect(records, Trigger::Publication(producer)),
            Err(error) => CollectionReport {
                scan_fault: Some(error),
                ..Default::default()
            },
        };
        report.report()
    }

    pub(super) fn retired(records: &DeploymentRecords, key: &ArtifactLocator, id: FileId) {
        ArtifactCollection::collect(records, Trigger::LastReader(key, id)).report();
    }
}

enum Removal {
    Removed,
    Deferred,
    Absent,
}

impl ArtifactCollection {
    fn collect(records: &DeploymentRecords, trigger: Trigger<'_>) -> CollectionReport {
        let mut report = CollectionReport::default();
        if let Err(error) = Self::scan(records, trigger, &mut report) {
            report.scan_fault = Some(error);
        }
        report
    }

    fn scan<'a>(
        records: &'a DeploymentRecords,
        trigger: Trigger<'a>,
        report: &mut CollectionReport,
    ) -> Result<(), RecordError> {
        let guard = records.transaction()?;
        let selected = records.durable_keys(&guard)?;
        let scope = CollectionScope {
            records,
            guard,
            selected,
            trigger,
        };
        let candidates = match scope.trigger {
            Trigger::LastReader(key, _) => vec![key.clone()],
            Trigger::Publication(_) => records
                .artifacts()
                .entries()?
                .iter()
                .filter_map(|path| path.file_name()?.to_str()?.to_owned().try_into().ok())
                .collect(),
        };
        for key in candidates {
            if scope.selected.contains(key.as_str()) {
                continue;
            }
            match Self::remove(&scope, &key) {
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
        let registry = scope.records.artifacts();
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
            Err(PrivateFileError::Missing(_))
                if matches!(scope.trigger, Trigger::Publication(_)) =>
            {
                directory.verify()?;
                ArtifactLease::reserve(directory)?
            }
            Err(error) => return Err(error.into()),
        };
        if let Trigger::Publication(producer) = scope.trigger {
            producer.verify()?;
        }
        // Serialization excludes selection writers. Re-read after
        // acquiring the marker to catch a changed external binding too.
        let selected = scope.records.durable_keys(&scope.guard)?;
        if selected != scope.selected || selected.contains(key.as_str()) {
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
