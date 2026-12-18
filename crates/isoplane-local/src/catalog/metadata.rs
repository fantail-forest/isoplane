//! A catalog scoped to a single revision. Only a preparation read
//! crosses from the public descriptor to the private snapshot.
use super::{
    records::{BoundRevision, DeploymentRecords},
    LocalApplicationCatalog,
};
use crate::settings::LocalSecretStore;
#[cfg(feature = "development")]
use isoplane_contracts::config::AppManifest;
use isoplane_contracts::{
    identity::{HostGrant, Revision},
    lifecycle::{PublicationCondition, TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::{
        ApplicationMetadataSource, Descriptor, PreparationRecord, RecordError,
    },
    application_secret_source::{ApplicationSecretSource, SettingsSnapshot},
};
use std::sync::Arc;

struct RevisionMetadata {
    records: BoundRevision,
    secrets: Arc<dyn ApplicationSecretSource>,
}

fn frozen(
    owner: &str,
    condition: &PublicationCondition,
    settings: SettingsSnapshot,
    scope: TemplateScope,
) -> Result<Arc<dyn ApplicationSecretSource>, RecordError> {
    settings.authorize(owner, &condition.revision)?;
    if condition.settings != settings.epoch() {
        return Err(RecordError::Stale);
    }
    Ok(Arc::new(LocalSecretStore::frozen(owner, settings, scope)))
}

#[cfg(feature = "development")]
pub(crate) fn session_revision(
    owner: String,
    policy: AppManifest,
    condition: PublicationCondition,
    settings: SettingsSnapshot,
) -> Result<Box<dyn ApplicationMetadataSource>, RecordError> {
    let scope = TemplateScope::Session;
    let secrets = frozen(&owner, &condition, settings, scope)?;
    let descriptor = Descriptor {
        owner,
        policy,
        condition,
        template: None,
    };
    let records = DeploymentRecords::publishable(descriptor, scope)?;
    Ok(Box::new(LocalApplicationCatalog(RevisionMetadata {
        records,
        secrets,
    })))
}

#[cfg(unix)]
pub(crate) fn staged_revision(
    staged: &super::StagedRecord,
    condition: &PublicationCondition,
    settings: SettingsSnapshot,
) -> Result<Box<dyn ApplicationMetadataSource>, RecordError> {
    let secrets = frozen(
        &staged.descriptor().owner,
        condition,
        settings,
        TemplateScope::Installation,
    )?;
    let records = staged.bind(condition)?;
    Ok(Box::new(LocalApplicationCatalog(RevisionMetadata {
        records,
        secrets,
    })))
}

/// Bind both the initial grant and any later reload to the pinned receipt.
/// Neither read consults current routes or a preparation snapshot.
#[cfg(unix)]
pub(crate) fn installed_revision(
    owner: &str,
    registry: &std::path::Path,
    receipt: &crate::artifacts::DeploymentReceipt,
) -> Result<
    (
        impl ApplicationMetadataSource,
        impl Fn() -> Result<(), isoplane_providers::application_secret_source::SettingsError>
            + Send
            + Sync
            + 'static,
    ),
    RecordError,
> {
    let descriptor = Descriptor {
        owner: owner.to_owned(),
        policy: receipt.manifest.clone(),
        condition: receipt.condition(),
        template: Some(receipt.template().map_err(|_| RecordError::Corrupt)?),
    };
    let (reader, recheck) = LocalSecretStore::readback(owner, registry, receipt)?;
    let catalog = LocalApplicationCatalog::readback(descriptor, Arc::new(reader))?;
    Ok((catalog, recheck))
}

#[cfg(unix)]
impl LocalApplicationCatalog<RevisionMetadata> {
    fn readback(
        descriptor: Descriptor,
        secrets: Arc<dyn ApplicationSecretSource>,
    ) -> Result<Self, RecordError> {
        Ok(Self(RevisionMetadata {
            records: DeploymentRecords::readback(descriptor)?,
            secrets,
        }))
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource for LocalApplicationCatalog<RevisionMetadata> {
    async fn describe(&self, revision: &Revision) -> Result<Descriptor, RecordError> {
        self.0.records.describe(revision)
    }

    async fn preparation(&self, revision: &Revision) -> Result<PreparationRecord, RecordError> {
        let descriptor = self.0.records.unpublished(revision)?;
        let settings = self.0.secrets.snapshot(revision).await?;
        settings.authorize(&descriptor.owner, revision)?;
        if settings.epoch() != descriptor.condition.settings {
            return Err(RecordError::Stale);
        }
        // No record lock spans the provider read. The descriptor is immutable,
        // but publication may have finished while the read was suspended.
        self.0.records.unpublished(revision)?;
        Ok(PreparationRecord {
            descriptor,
            settings,
        })
    }

    async fn host_grant(
        &self,
        revision: &Revision,
        receipt: &TemplateReference,
    ) -> Result<HostGrant, RecordError> {
        let descriptor = self.0.records.describe(revision)?;
        if descriptor.template.as_ref() != Some(receipt) {
            return Err(RecordError::Stale);
        }
        let grant = self.0.secrets.host_grant(revision, receipt).await?;
        grant.verify(&descriptor.owner, receipt)?;
        if grant.epoch() != descriptor.condition.settings {
            return Err(RecordError::Stale);
        }
        Ok(grant)
    }

    async fn commit_template(
        &self,
        expected: PublicationCondition,
        reference: TemplateReference,
    ) -> Result<(), RecordError> {
        self.0.records.commit_template(expected, reference)
    }
}

#[cfg(unix)]
mod startup;
#[cfg(unix)]
pub use startup::{serving, CandidateInventory, ServingCatalog, StartupInventory};

#[cfg(test)]
mod tests;
