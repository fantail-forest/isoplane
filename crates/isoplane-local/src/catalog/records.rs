//! Selection files and immutable revision records have different authorities.
//! Both live under the same producer exclusion for an installation.
use isoplane_contracts::{
    identity::Revision,
    lifecycle::{PublicationCondition, TemplateReference, TemplateScope},
};
use isoplane_providers::application_metadata_source::{Descriptor, RecordError};
use std::sync::{Arc, OnceLock};

#[cfg(unix)]
pub(super) mod installation;

#[derive(Clone)]
pub struct DeploymentRecords<Scope>(Scope);

pub(super) type BoundRevision = Arc<DeploymentRecords<RevisionRecord>>;

pub(super) struct RevisionRecord {
    initial: Descriptor,
    publication: Option<TemplateScope>,
    winner: OnceLock<TemplateReference>,
}

impl DeploymentRecords<RevisionRecord> {
    pub(super) fn publishable(
        descriptor: Descriptor,
        scope: TemplateScope,
    ) -> Result<BoundRevision, RecordError> {
        let revision = &descriptor.condition.revision;
        if descriptor.owner.trim().is_empty()
            || revision.app.trim().is_empty()
            || revision.version.as_str().trim().is_empty()
        {
            return Err(RecordError::Denied);
        }
        if descriptor.policy.name != revision.app || descriptor.template.is_some() {
            return Err(RecordError::Stale);
        }
        Ok(Arc::new(Self(RevisionRecord {
            initial: descriptor,
            publication: Some(scope),
            winner: OnceLock::new(),
        })))
    }

    #[cfg(unix)]
    pub(super) fn readback(mut descriptor: Descriptor) -> Result<BoundRevision, RecordError> {
        let reference = descriptor.template.take().ok_or(RecordError::Missing)?;
        if descriptor.owner.trim().is_empty()
            || reference.scope != TemplateScope::Installation
            || reference.revision != descriptor.condition.revision
            || reference.runtime != descriptor.condition.runtime
            || descriptor.policy.name != reference.revision.app
        {
            return Err(RecordError::Corrupt);
        }
        Ok(Arc::new(Self(RevisionRecord {
            initial: descriptor,
            publication: None,
            winner: OnceLock::from(reference),
        })))
    }

    fn authorize(&self, revision: &Revision) -> Result<(), RecordError> {
        if &self.0.initial.condition.revision == revision {
            Ok(())
        } else {
            Err(RecordError::Denied)
        }
    }

    pub(super) fn describe(&self, revision: &Revision) -> Result<Descriptor, RecordError> {
        self.authorize(revision)?;
        let mut descriptor = self.0.initial.clone();
        descriptor.template = self.0.winner.get().cloned();
        Ok(descriptor)
    }

    pub(super) fn unpublished(&self, revision: &Revision) -> Result<Descriptor, RecordError> {
        if self.0.publication.is_none() {
            return Err(RecordError::Denied);
        }
        let descriptor = self.describe(revision)?;
        if descriptor.template.is_some() {
            return Err(RecordError::Stale);
        }
        Ok(descriptor)
    }

    pub(super) fn commit_template(
        &self,
        expected: PublicationCondition,
        reference: TemplateReference,
    ) -> Result<(), RecordError> {
        self.authorize(&expected.revision)?;
        if self.0.publication != Some(reference.scope) {
            return Err(RecordError::Denied);
        }
        if self.0.initial.condition != expected
            || reference.revision != expected.revision
            || reference.runtime != expected.runtime
            || (reference.scope == TemplateScope::Session
                && reference.settings != expected.settings.session_digest())
        {
            return Err(RecordError::Stale);
        }
        // The inputs cannot change. Only the first reference can win,
        // even if two callers observe an empty record simultaneously.
        let winner = self.0.winner.get_or_init(|| reference.clone());
        if winner == &reference {
            Ok(())
        } else {
            Err(RecordError::Stale)
        }
    }
}
