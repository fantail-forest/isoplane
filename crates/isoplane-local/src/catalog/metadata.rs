//! A catalog scoped to a single revision. Only a preparation read
//! crosses from the public descriptor to the private snapshot.
use super::{
    records::{BoundRevision, DeploymentRecords},
    LocalApplicationCatalog,
};
use crate::settings::LocalSecretStore;
use isoplane_contracts::{
    config::AppManifest,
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

pub(crate) struct RevisionMetadata {
    records: BoundRevision,
    secrets: Arc<dyn ApplicationSecretSource>,
}

impl LocalApplicationCatalog<RevisionMetadata> {
    pub(crate) fn session_revision(
        owner: String,
        policy: AppManifest,
        condition: PublicationCondition,
        settings: SettingsSnapshot,
    ) -> Result<Self, RecordError> {
        let scope = TemplateScope::Session;
        settings.authorize(&owner, &condition.revision)?;
        if condition.settings != settings.epoch() {
            return Err(RecordError::Stale);
        }
        let secrets = LocalSecretStore::frozen(&owner, settings, scope);
        let descriptor = Descriptor {
            owner,
            policy,
            condition,
            template: None,
        };
        Ok(Self(RevisionMetadata {
            records: DeploymentRecords::publishable(descriptor, scope)?,
            secrets: Arc::new(secrets),
        }))
    }

    #[cfg(unix)]
    pub(crate) fn staged_revision(
        staged: &super::StagedRecord,
        condition: &PublicationCondition,
        settings: SettingsSnapshot,
    ) -> Result<Self, RecordError> {
        let owner = &staged.descriptor().owner;
        settings.authorize(owner, &condition.revision)?;
        if condition.settings != settings.epoch() {
            return Err(RecordError::Stale);
        }
        let records = staged.bind(condition)?;
        let secrets = LocalSecretStore::frozen(owner, settings, TemplateScope::Installation);
        Ok(Self(RevisionMetadata {
            records,
            secrets: Arc::new(secrets),
        }))
    }

    #[cfg(unix)]
    pub(crate) fn readback(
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
