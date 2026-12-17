//! Readers are bound to one verified installation or one local session.
//! The index holds no strong references. The caller hands the initial lease
//! to the engine, which keeps the descriptor reachable through final drain.
use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::{SelectionVerifier, TemplateScope},
};
use isoplane_providers::artifact_manager::{
    ArtifactError, ArtifactManager, Executable, TemplateLease,
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

pub struct LocalArtifactStore<I> {
    scope: TemplateScope,
    verifier: Option<SelectionVerifier>,
    available: Mutex<HashMap<Revision, Weak<TemplateLease<I>>>>,
}

impl<I> LocalArtifactStore<I> {
    /// Development products cannot satisfy restart proofs.
    pub fn session() -> Self {
        Self {
            scope: TemplateScope::Session,
            verifier: None,
            available: Default::default(),
        }
    }

    #[cfg(unix)]
    pub fn installed(records: &crate::catalog::DeploymentRecords) -> Self {
        Self {
            scope: TemplateScope::Installation,
            verifier: Some(records.verifier()),
            available: Default::default(),
        }
    }

    pub fn bind_session(
        &self,
        lease: TemplateLease<I>,
    ) -> Result<Arc<TemplateLease<I>>, ArtifactError> {
        if self.scope != TemplateScope::Session {
            return Err(ArtifactError::Denied);
        }
        self.bind(lease)
    }

    fn bind(&self, lease: TemplateLease<I>) -> Result<Arc<TemplateLease<I>>, ArtifactError> {
        let revision = &lease.reference.revision;
        if lease.reference.scope != self.scope {
            return Err(ArtifactError::Denied);
        }
        lease.verify(revision, &lease.reference.runtime)?;
        let mut index = self.available.lock();
        if let Some(current) = index.get(revision).and_then(Weak::upgrade) {
            if current.reference == lease.reference
                && current.owner == lease.owner
                && current.policy == lease.policy
                && current.tier == lease.tier
                && current.grant.epoch() == lease.grant.epoch()
            {
                return Ok(current);
            }
            return Err(ArtifactError::Conflict);
        }
        if index.len() == index.capacity() {
            index.retain(|_, lease| lease.strong_count() != 0);
        }
        let lease = Arc::new(lease);
        index.insert(lease.reference.revision.clone(), Arc::downgrade(&lease));
        Ok(lease)
    }
}

#[async_trait::async_trait]
impl<I: Send + Sync + 'static> ArtifactManager<I> for LocalArtifactStore<I> {
    fn verifier(&self) -> Option<SelectionVerifier> {
        self.verifier.clone()
    }

    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<I>, ArtifactError> {
        let Some(lease) = self.available.lock().get(revision).and_then(Weak::upgrade) else {
            return Ok(Executable::Unprepared);
        };
        lease.verify(revision, runtime)?;
        Ok(Executable::Ready(lease))
    }
}

#[cfg(unix)]
use crate::catalog::{records::ArtifactBacking, DeploymentPin};

/// Read a leased installation through its exact receipt. The decoder has
/// access to the sandbox and its validated baseline, with no selection handle.
#[cfg(unix)]
pub struct ExecutableLoader<'a> {
    owner: &'a str,
    registry: &'a std::path::Path,
}

#[cfg(unix)]
impl<'a> ExecutableLoader<'a> {
    pub fn new(owner: &'a str, registry: &'a std::path::Path) -> Self {
        Self { owner, registry }
    }

    pub async fn load<I>(
        &self,
        store: &LocalArtifactStore<I>,
        pin: DeploymentPin,
        decode: impl FnOnce(super::DeploymentReceipt, ArtifactBacking) -> Result<I, ArtifactError>,
    ) -> Result<Arc<TemplateLease<I>>, ArtifactError> {
        use isoplane_providers::application_secret_source::ApplicationSecretSource;
        if store.scope != TemplateScope::Installation {
            return Err(ArtifactError::Denied);
        }
        let (receipt, backing) = pin.into_parts();
        let reference = receipt.template().map_err(|_| ArtifactError::Corrupt)?;
        let reader =
            crate::settings::LocalSecretStore::installed(self.owner, self.registry, &receipt)?;
        let grant = reader.host_grant(&reference.revision, &reference).await?;
        let policy = receipt.manifest.clone();
        let image = decode(receipt, backing)?;
        store.bind(TemplateLease {
            reference,
            owner: self.owner.to_owned(),
            policy,
            grant,
            tier: isoplane_contracts::identity::CodeTier::Optimized,
            image,
        })
    }
}
