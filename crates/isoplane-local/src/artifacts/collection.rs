//! Reclaim retired application layers after a durable selection read.
use super::ArtifactLease;
use crate::catalog::{record_io as io, RecordError};
use std::collections::HashSet;
use std::path::Path;

/// Only deployment records can supply a flushed selection view under
/// the installation transaction. Readers retain the same lease as writers.
pub struct ArtifactCollection<'a> {
    registry: &'a Path,
}

impl<'a> ArtifactCollection<'a> {
    pub(crate) fn at(registry: &'a Path) -> Self {
        Self { registry }
    }

    pub(crate) fn collect(&self, selected: &HashSet<String>) -> Result<(), RecordError> {
        for entry in std::fs::read_dir(self.registry)
            .map_err(|e| io("reading artifacts", self.registry, e))?
        {
            let entry = entry.map_err(|e| io("reading artifact", self.registry, e))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with("artifact-") || selected.contains(name) {
                continue;
            }
            self.remove_if_unowned(&entry.path())?;
        }
        Ok(())
    }

    pub(crate) fn retired(&self, key: &str) -> Result<(), RecordError> {
        if key.starts_with("artifact-") {
            self.remove_if_unowned(&self.registry.join(key))?;
        }
        Ok(())
    }

    fn remove_if_unowned(&self, directory: &Path) -> Result<(), RecordError> {
        let lease = match ArtifactLease::try_acquire(directory) {
            Ok(lease) => lease,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !directory
                    .try_exists()
                    .map_err(|e| io("checking retired artifact", directory, e))?
                {
                    return Ok(());
                }
                // Allocation and marker creation share this transaction. A directory
                // without a marker was abandoned before the producer claimed it.
                Some(
                    ArtifactLease::create(directory)
                        .map_err(|error| io("claiming abandoned publication", directory, error))?,
                )
            }
            Err(error) => return Err(io("claiming retired artifact", directory, error)),
        };
        if let Some(_lease) = lease {
            std::fs::remove_dir_all(directory)
                .map_err(|e| io("removing retired artifact", directory, e))?;
        }
        Ok(())
    }
}
