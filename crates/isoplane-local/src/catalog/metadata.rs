//! Each constructor binds one role. No operation can promote a routing
//! reader, a startup inventory or a private attempt to another role.
use super::LocalApplicationCatalog;
use isoplane_contracts::{
    identity::Revision,
    lifecycle::{PublicationCondition, TemplateReference, TemplateScope},
};
use parking_lot::Mutex;
use std::sync::Arc;
use {
    isoplane_contracts::identity::HostGrant,
    isoplane_providers::{
        application_metadata_source::{
            ApplicationMetadataSource, Descriptor, PreparationRecord, RecordError,
        },
        application_secret_source::{ApplicationSecretSource, SettingsError, SettingsSnapshot},
    },
};

pub struct RevisionMetadata {
    owner: String,
    policy: isoplane_contracts::config::AppManifest,
    condition: PublicationCondition,
    template: Mutex<Option<TemplateReference>>,
    scope: TemplateScope,
    authority: Authority,
}

enum Authority {
    Frozen(SettingsSnapshot),
    Installed(Arc<dyn ApplicationSecretSource>),
}

impl LocalApplicationCatalog<RevisionMetadata> {
    /// Freeze one authorized deployment. The producer holds its installation
    /// lock through publication and handoff. Session records never reach disk.
    pub fn production(
        owner: String,
        policy: isoplane_contracts::config::AppManifest,
        condition: PublicationCondition,
        settings: SettingsSnapshot,
        scope: TemplateScope,
    ) -> Result<Self, RecordError> {
        settings
            .authorize(&owner, &condition.revision)
            .map_err(record_error)?;
        if condition.settings != settings.epoch() || policy.name != condition.revision.app {
            return Err(RecordError::Stale);
        }
        Ok(Self(RevisionMetadata {
            owner,
            policy,
            condition,
            template: Mutex::new(None),
            scope,
            authority: Authority::Frozen(settings),
        }))
    }

    /// Read only the stored grant matching this exact verified receipt.
    pub fn readback(
        descriptor: Descriptor,
        reader: Arc<dyn ApplicationSecretSource>,
    ) -> Result<Self, RecordError> {
        let reference = descriptor.template.ok_or(RecordError::Missing)?;
        if reference.scope != TemplateScope::Installation
            || reference.revision != descriptor.condition.revision
            || reference.runtime != descriptor.condition.runtime
            || descriptor.policy.name != reference.revision.app
        {
            return Err(RecordError::Corrupt);
        }
        Ok(Self(RevisionMetadata {
            owner: descriptor.owner,
            policy: descriptor.policy,
            condition: descriptor.condition,
            template: Mutex::new(Some(reference)),
            scope: TemplateScope::Installation,
            authority: Authority::Installed(reader),
        }))
    }
}

fn record_error(error: SettingsError) -> RecordError {
    match error {
        SettingsError::Denied => RecordError::Denied,
        SettingsError::Missing => RecordError::Missing,
        SettingsError::Malformed | SettingsError::UnsafePermissions | SettingsError::WrongEpoch => {
            RecordError::Corrupt
        }
        SettingsError::Unavailable => RecordError::Unavailable,
    }
}

impl RevisionMetadata {
    fn check(&self, revision: &Revision) -> Result<(), RecordError> {
        if &self.condition.revision != revision {
            return Err(RecordError::Denied);
        }
        Ok(())
    }

    fn descriptor(&self) -> Descriptor {
        Descriptor {
            owner: self.owner.clone(),
            policy: self.policy.clone(),
            condition: self.condition.clone(),
            template: self.template.lock().clone(),
        }
    }
}

#[async_trait::async_trait]
impl ApplicationMetadataSource for LocalApplicationCatalog<RevisionMetadata> {
    async fn describe(&self, revision: &Revision) -> Result<Descriptor, RecordError> {
        self.0.check(revision)?;
        Ok(self.0.descriptor())
    }

    async fn preparation(&self, revision: &Revision) -> Result<PreparationRecord, RecordError> {
        let Authority::Frozen(settings) = &self.0.authority else {
            return Err(RecordError::Denied);
        };
        self.0.check(revision)?;
        let descriptor = self.0.descriptor();
        if descriptor.template.is_some() || settings.epoch() != descriptor.condition.settings {
            return Err(RecordError::Stale);
        }
        settings
            .authorize(&descriptor.owner, revision)
            .map_err(record_error)?;
        Ok(PreparationRecord {
            descriptor,
            settings: settings.clone(),
        })
    }

    async fn host_grant(
        &self,
        revision: &Revision,
        receipt: &TemplateReference,
    ) -> Result<HostGrant, RecordError> {
        self.0.check(revision)?;
        if self.0.template.lock().as_ref() != Some(receipt) {
            return Err(RecordError::Stale);
        }
        let grant = match &self.0.authority {
            Authority::Frozen(settings) if self.0.scope == TemplateScope::Session => {
                settings.authorize(&self.0.owner, revision)
            }
            Authority::Frozen(_) => return Err(RecordError::Denied),
            Authority::Installed(reader) => reader.host_grant(revision, receipt).await,
        }
        .map_err(record_error)?;
        if grant.epoch() != self.0.condition.settings {
            return Err(RecordError::Corrupt);
        }
        grant.verify(&self.0.owner, receipt).map_err(record_error)?;
        Ok(grant)
    }

    async fn commit_template(
        &self,
        expected: PublicationCondition,
        reference: TemplateReference,
    ) -> Result<(), RecordError> {
        let Authority::Frozen(settings) = &self.0.authority else {
            return Err(RecordError::Denied);
        };
        self.0.check(&expected.revision)?;
        if self.0.scope != reference.scope {
            return Err(RecordError::Denied);
        }
        let mut winner = self.0.template.lock();
        if self.0.condition != expected
            || reference.revision != expected.revision
            || reference.runtime != expected.runtime
            || (reference.scope == TemplateScope::Session
                && reference.settings.0 != settings.epoch().0)
        {
            return Err(RecordError::Stale);
        }
        match &*winner {
            Some(current) if current == &reference => Ok(()),
            Some(_) => Err(RecordError::Stale),
            None => {
                *winner = Some(reference);
                Ok(())
            }
        }
    }
}

#[cfg(unix)]
mod startup;
#[cfg(unix)]
pub use startup::{CandidateInventory, StartupInventory};

#[cfg(test)]
mod tests;
