//! A writer owns private staging only. Selection is impossible until the
//! provider reopens the frozen settings and the persisted application.
use super::{
    baseline::{read_error, storage, write_error},
    loader::private,
    receipt::{StoredBase, StoredInputs},
    ArtifactLease, DeploymentReceipt,
};
use crate::protected::Directory;
use crate::{
    artifacts::DeploymentPin,
    catalog::{record_io, DeploymentLock, RecordError},
    protected,
    settings::{SealTarget, SettingsDigest},
};
use isoplane_providers::{
    application_metadata_source::Descriptor, artifact_manager::ArtifactError,
};
use isoplane_sandbox::wasm_sandbox::{ApplicationPlan, PreparedTemplate};
use std::os::unix::fs::PermissionsExt;

#[cfg(feature = "offline-publication")]
mod offline;
#[cfg(feature = "offline-publication")]
pub use offline::offline;

pub(crate) struct ArtifactWriter<A = Producer> {
    registry: Directory,
    authority: A,
}

pub(crate) struct Producer {
    release: Option<super::release::InstalledRelease>,
    producer: std::sync::Arc<crate::catalog::DeploymentLock>,
}

pub(super) struct StagedCapture {
    owner: String,
    producer: std::sync::Arc<crate::catalog::DeploymentLock>,
    receipt: DeploymentReceipt,
    lock: ArtifactLease,
    directory: tempfile::TempDir,
}

impl StagedCapture {
    pub(super) fn seal_target(&mut self) -> SealTarget<'_> {
        SealTarget::new(&self.owner, &self.lock, &mut self.receipt)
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
    let directory = tempfile::Builder::new()
        .prefix("artifact-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(registry.path())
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
    pub(super) fn new(
        producer: std::sync::Arc<crate::catalog::DeploymentLock>,
        release: Option<super::release::InstalledRelease>,
    ) -> Self {
        Self {
            registry: producer.registry().clone(),
            authority: Producer { producer, release },
        }
    }

    fn base(&self, plan: &ApplicationPlan) -> Result<Option<StoredBase>, ArtifactError> {
        let Some(image) = plan.base.baseline_hash() else {
            return Ok(None);
        };
        if let Some(release) = &self.authority.release {
            return release.receipt(image).map(Some);
        }
        let request = plan.bundle.baseline();
        let key = super::LocalBaselineCache::key(&request)?;
        let name = super::baseline::name(
            &request
                .source
                .identity()
                .map_err(|_| ArtifactError::Corrupt)?,
        );
        let digest = protected::read(&self.registry.path().join(format!(".{name}.sha256")), 33)
            .map_err(private)?
            .try_into()
            .map_err(|_| ArtifactError::Corrupt)?;
        Ok(Some(StoredBase {
            key,
            digest,
            image,
            release: None,
        }))
    }

    /// The directory and its marker are allocated in one collector
    /// transaction. A failure drops the private directory and its lease.
    pub(super) fn stage(
        &self,
        artifact: PreparedTemplate,
        plan: &ApplicationPlan,
        descriptor: &Descriptor,
    ) -> Result<StagedCapture, ArtifactError> {
        let expected: &isoplane_contracts::lifecycle::PublicationCondition = &descriptor.condition;
        if descriptor.template.is_some() || descriptor.policy.name != expected.revision.app {
            return Err(ArtifactError::Conflict);
        }
        self.authority
            .producer
            .verify()
            .map_err(|_| ArtifactError::Denied)?;
        let inputs =
            StoredInputs::bind(expected, self.base(plan)?).map_err(|_| ArtifactError::Corrupt)?;
        let (directory, lock) =
            new_publication(&self.authority.producer).map_err(|_| ArtifactError::Storage)?;
        if let Some(source) = &inputs.baseline {
            protected::write_new(&directory.path().join("baseline"), source.name().as_bytes())
                .map_err(|_| ArtifactError::Storage)?;
        }
        let path = directory.path().join("prepared");
        artifact.publish(&path).map_err(write_error)?;
        let digest = plan
            .base
            .sandbox()
            .prepared_manifest_sha256(&path)
            .map_err(read_error)?;
        if artifact.manifest_sha256().map_err(read_error)? != digest {
            return Err(ArtifactError::Corrupt);
        }
        let key = directory
            .path()
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or(ArtifactError::Storage)?;
        let receipt = DeploymentReceipt {
            version: expected.revision.version.clone(),
            manifest: descriptor.policy.clone(),
            runtime_profile: expected.runtime.clone(),
            settings_digest: String::new(),
            manifest_sha256: hex::encode(digest),
            artifact_key: key
                .to_owned()
                .try_into()
                .map_err(|_| ArtifactError::Storage)?,
            inputs,
        };
        Ok(StagedCapture {
            owner: descriptor.owner.clone(),
            producer: self.authority.producer.clone(),
            directory,
            receipt,
            lock,
        })
    }

    /// Consume only the sealed image issued by this producer. Neither
    /// the writer nor the activation path receives private source access.
    pub(super) fn finish(
        &self,
        staged: StagedCapture,
        digest: SettingsDigest,
    ) -> Result<DeploymentPin, ArtifactError> {
        if !std::sync::Arc::ptr_eq(&staged.producer, &self.authority.producer)
            || staged.directory.path().parent() != Some(self.registry.path())
            || staged.receipt.settings_digest != hex::encode(digest.0)
        {
            return Err(ArtifactError::Conflict);
        }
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
            staged.receipt,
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
        protected::directory(records.registry()).unwrap();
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
            let receipt = DeploymentReceipt {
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
                manifest_sha256: "01".repeat(32),
                settings_digest: String::new(),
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
        assert_eq!(
            candidate.receipt().template().unwrap().settings,
            first_digest
        );
    }
}
