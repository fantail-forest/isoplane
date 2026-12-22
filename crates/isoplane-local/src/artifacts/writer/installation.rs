//! A writer owns private staging only. Selection is impossible until the
//! provider reopens the frozen settings and the persisted application.
use super::{write_image, ArtifactWriter};
use crate::artifacts::{
    failure::{read_error, storage},
    loader::VerifiedOutput,
    receipt::{SettingsBinding, StoredBase, StoredInputs},
    ArtifactLease, StagedReceipt,
};
use crate::{
    artifacts::DeploymentPin,
    catalog::{record_io, DeploymentLock, RecordError},
    protected,
    settings::SettingsDigest,
};
use isoplane_contracts::identity::Revision;
use isoplane_providers::{
    application_secret_source::SettingsError, artifact_manager::ArtifactError,
};

#[cfg(feature = "offline-publication")]
mod offline;

pub(in crate::artifacts) struct Producer {
    baseline: Option<StoredBase>,
    producer: std::sync::Arc<crate::catalog::DeploymentLock>,
}

pub(in crate::artifacts) struct StagedCapture {
    owner: String,
    producer: std::sync::Arc<crate::catalog::DeploymentLock>,
    receipt: StagedReceipt,
    lock: ArtifactLease,
    directory: tempfile::TempDir,
}

/// This borrow pins the publication and its exact manifest until the
/// envelope digest has been installed in the pending receipt.
pub(crate) struct SealTarget<'a> {
    owner: &'a str,
    publication: &'a ArtifactLease,
    receipt: &'a mut StagedReceipt,
}

impl<'a> SealTarget<'a> {
    #[cfg(test)]
    pub(crate) fn new(
        owner: &'a str,
        publication: &'a ArtifactLease,
        receipt: &'a mut StagedReceipt,
    ) -> Self {
        Self {
            owner,
            publication,
            receipt,
        }
    }

    pub(crate) fn identity(&self) -> (&'a str, Revision) {
        (self.owner, self.receipt.revision())
    }

    /// Only a completed write against the same lease can finish this receipt.
    pub(crate) fn write(
        self,
        persist: impl FnOnce(&std::path::Path, SettingsBinding) -> Result<SettingsDigest, SettingsError>,
    ) -> Result<SettingsDigest, SettingsError> {
        self.publication.verify()?;
        let directory = self.publication.directory();
        if self.receipt.settings_digest.is_some()
            || directory.file_name() != Some(std::ffi::OsStr::new(self.receipt.locator().as_str()))
        {
            return Err(SettingsError::WrongEpoch);
        }
        let digest = persist(directory, self.receipt.settings_binding()?)?;
        self.publication.verify()?;
        self.receipt.settings_digest = Some(digest);
        Ok(digest)
    }
}

impl StagedCapture {
    pub(in crate::artifacts) fn seal_target(&mut self) -> SealTarget<'_> {
        SealTarget {
            owner: &self.owner,
            publication: &self.lock,
            receipt: &mut self.receipt,
        }
    }
}

/// Allocation and marker creation share a transaction with collection.
/// Missing markers become eligible only after this transaction has ended.
pub(crate) fn new_publication(
    producer: &DeploymentLock,
) -> Result<(tempfile::TempDir, ArtifactLease), RecordError> {
    let records = producer.verify()?;
    let transaction = records.transaction()?;
    let registry = records.artifacts();
    let directory = crate::artifacts::directory::temporary(Some(registry.path()), "artifact-")
        .map_err(|error| record_io("allocating publication", registry.path(), error))?;
    let name = directory
        .path()
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| RecordError::Identity("publication".into()))?;
    let lease = ArtifactLease::reserve(registry.child(name, false)?)?;
    transaction.verify(records)?;
    Ok((directory, lease))
}

impl ArtifactWriter {
    pub(in crate::artifacts) fn new(
        producer: std::sync::Arc<crate::catalog::DeploymentLock>,
        baseline: Option<StoredBase>,
    ) -> Self {
        Self {
            registry: producer.registry().clone(),
            authority: Producer { producer, baseline },
        }
    }

    /// The directory and its marker are allocated in one collector
    /// transaction. A failure drops the private directory and its lease.
    pub(in crate::artifacts) fn stage(
        &self,
        output: VerifiedOutput,
    ) -> Result<StagedCapture, ArtifactError> {
        self.authority
            .producer
            .verify()
            .map_err(|_| ArtifactError::Denied)?;
        let expected_digest = output.digest();
        let (descriptor, product, engine) = output.into_installation();
        let expected = &descriptor.condition;
        if descriptor.template.is_some() || descriptor.policy.name != expected.revision.app {
            return Err(ArtifactError::Conflict);
        }
        let inputs = StoredInputs::bind(expected, self.authority.baseline.clone())?;
        let (directory, lock) =
            new_publication(&self.authority.producer).map_err(|_| ArtifactError::Storage)?;
        if let Some(source) = &inputs.baseline {
            protected::write_new(&directory.path().join("baseline"), source.name().as_bytes())
                .map_err(|_| ArtifactError::Storage)?;
        }
        let path = directory.path().join("prepared");
        write_image(&product, &path)?;
        let digest = engine.prepared_manifest_sha256(&path).map_err(read_error)?;
        if expected_digest != digest {
            return Err(ArtifactError::Corrupt);
        }
        let key = directory
            .path()
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or(ArtifactError::Storage)?;
        let receipt = StagedReceipt {
            version: expected.revision.version.clone(),
            manifest: descriptor.policy,
            runtime_profile: expected.runtime.clone(),
            settings_digest: None,
            manifest_sha256: digest,
            artifact_key: key
                .to_owned()
                .try_into()
                .map_err(|_| ArtifactError::Storage)?,
            inputs,
        };
        Ok(StagedCapture {
            owner: descriptor.owner,
            producer: self.authority.producer.clone(),
            directory,
            receipt,
            lock,
        })
    }

    /// Consume only the sealed image issued by this producer. Neither
    /// the writer nor the activation path receives private source access.
    pub(in crate::artifacts) fn finish(
        &self,
        staged: StagedCapture,
        digest: SettingsDigest,
    ) -> Result<DeploymentPin, ArtifactError> {
        if !std::sync::Arc::ptr_eq(&staged.producer, &self.authority.producer)
            || staged.directory.path().parent() != Some(self.registry.path())
        {
            return Err(ArtifactError::Conflict);
        }
        let receipt = staged.receipt.finish(digest)?;
        self.authority
            .producer
            .verify()
            .map_err(|_| ArtifactError::Denied)?;
        staged.lock.flush().map_err(storage)?;
        self.registry.flush().map_err(storage)?;
        // Readback and cancellation can outlive this call. After the
        // handoff only lease-aware collection may remove this directory.
        let _published = staged.directory.keep();
        Ok(DeploymentPin::from_publication(
            &staged.owner,
            &staged.producer,
            receipt,
            staged.lock,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog::DeploymentRecords, settings::SettingsCapture};
    use isoplane_contracts::identity::{Revision, RuntimeVersion};
    use isoplane_providers::application_secret_source::SettingsSnapshot;
    use std::sync::Arc;

    #[test]
    fn settings_digest_cannot_be_swapped_between_two_staging_leases() {
        let root = tempfile::tempdir().unwrap();
        let records = DeploymentRecords::open(&root.path().join("private")).unwrap();
        let owner = Arc::new(records.deployment().unwrap());
        protected::directory(records.artifacts().path()).unwrap();
        let writer = ArtifactWriter::new(owner.clone(), None);
        let settings = SettingsSnapshot::freeze(
            "owner",
            Revision::new("app", "one"),
            Default::default(),
            vec![],
        )
        .unwrap();
        let make = || {
            let (directory, lock) = new_publication(&owner).unwrap();
            let receipt = StagedReceipt {
                inputs: StoredInputs::fixture(settings.epoch()),
                manifest: toml::from_str("name='app'").unwrap(),
                version: "one".into(),
                runtime_profile: RuntimeVersion::SharedRuntime {
                    sdk_version: "1.0".into(),
                },
                artifact_key: directory
                    .path()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned()
                    .try_into()
                    .unwrap(),
                manifest_sha256: [1; 32],
                settings_digest: None,
            };
            let mut staged = StagedCapture {
                directory,
                lock,
                receipt,
                owner: "owner".into(),
                producer: owner.clone(),
            };
            let digest = SettingsCapture::seal(&settings, staged.seal_target()).unwrap();
            (staged, digest)
        };
        let (first, first_digest) = make();
        let (other, other_digest) = make();
        assert_ne!(first_digest, other_digest);
        let abandoned = other.directory.path().to_owned();
        assert!(matches!(
            writer.finish(other, first_digest),
            Err(ArtifactError::Conflict)
        ));
        assert!(!abandoned.exists());
        let candidate = writer.finish(first, first_digest).unwrap();
        assert_eq!(candidate.receipt().template().settings, first_digest);
    }
}
