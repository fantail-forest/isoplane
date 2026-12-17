//! A writer owns private staging only. Selection is impossible until the
//! provider reopens the frozen settings and the persisted application.
use super::{
    baseline::{read_error, storage, write_error},
    loader::private,
    receipt::{StoredBase, StoredInputs},
    ArtifactLease, DeploymentReceipt,
};
use crate::{
    catalog::{new_publication, DeploymentPin},
    protected,
    settings::SettingsCapture,
};
use isoplane_providers::{
    application_metadata_source::PreparationRecord,
    application_secret_source::{SettingsError, SettingsSnapshot},
    artifact_manager::ArtifactError,
};
use isoplane_sandbox::wasm_sandbox::image::{
    application::ApplicationPlan, format::PreparedTemplate,
};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

#[cfg(feature = "offline-publication")]
mod offline;

pub(crate) struct ArtifactWriter<A = Producer> {
    registry: PathBuf,
    authority: A,
}

pub(crate) struct Producer {
    release: Option<super::release::InstalledRelease>,
    producer: std::sync::Arc<crate::catalog::DeploymentLock>,
}

pub(super) struct StagedCapture {
    receipt: DeploymentReceipt,
    lock: ArtifactLease,
    directory: tempfile::TempDir,
}

impl ArtifactWriter {
    pub(super) fn new(
        registry: &Path,
        producer: std::sync::Arc<crate::catalog::DeploymentLock>,
        release: Option<super::release::InstalledRelease>,
    ) -> Self {
        Self {
            registry: registry.to_owned(),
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
        let digest = protected::read(&self.registry.join(format!(".{name}.sha256")), 33)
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
        record: &PreparationRecord,
    ) -> Result<StagedCapture, ArtifactError> {
        let descriptor = &record.descriptor;
        let expected = &descriptor.condition;
        let inputs =
            StoredInputs::bind(expected, self.base(plan)?).map_err(|_| ArtifactError::Corrupt)?;
        let (directory, lock) =
            new_publication(&self.registry).map_err(|_| ArtifactError::Storage)?;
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
            directory,
            receipt,
            lock,
        })
    }

    /// Seal the settings only against the manifest digest read from disk.
    pub(super) fn finish(
        &self,
        mut staged: StagedCapture,
        record: &PreparationRecord,
    ) -> Result<DeploymentPin, ArtifactError> {
        if staged.directory.path().parent() != Some(&self.registry)
            || staged.receipt.condition() != record.descriptor.condition
        {
            return Err(ArtifactError::Conflict);
        }
        Self::seal_settings(
            staged.directory.path(),
            &record.descriptor.owner,
            &mut staged.receipt,
            &record.settings,
        )?;
        File::open(staged.directory.path())
            .and_then(|parent| parent.sync_all())
            .map_err(storage)?;
        File::open(&self.registry)
            .and_then(|parent| parent.sync_all())
            .map_err(storage)?;
        // Readback and cancellation can outlive this call. After the
        // handoff only lease-aware collection may remove this directory.
        let _published = staged.directory.keep();
        Ok(DeploymentPin::from_publication(
            &record.descriptor.owner,
            &self.authority.producer,
            staged.receipt,
            staged.lock,
        ))
    }

    pub(crate) fn seal_settings(
        directory: &Path,
        owner: &str,
        receipt: &mut DeploymentReceipt,
        settings: &SettingsSnapshot,
    ) -> Result<(), SettingsError> {
        if directory.file_name() != Some(std::ffi::OsStr::new(receipt.artifact_key.as_str())) {
            return Err(SettingsError::WrongEpoch);
        }
        settings.authorize(owner, &receipt.revision())?;
        let digest = SettingsCapture::seal(directory, owner, receipt, settings)?;
        receipt.settings_digest = hex::encode(digest.0);
        Ok(())
    }
}
