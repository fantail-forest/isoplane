//! An installed or project image is bound to one trusted publication.
//! No adapter outside this sandbox receives a mutable store or mapping.
use super::{ActivationImage, InstanceSource};
use crate::wasm_sandbox::{
    api::{ActivationError, ExecutableLease},
    PlatformServices, ReservedMapping, StoreBackend,
};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, Revision, RuntimeVersion},
    lifecycle::TemplateReference,
};
use isoplane_providers::artifact_manager::{ArtifactError, TemplateLease};
use std::sync::{Arc, Weak};

pub struct ServingTemplate {
    reference: TemplateReference,
    policy: AppManifest,
    owner: String,
    tier: CodeTier,
    source: Arc<dyn InstanceSource>,
}

/// Tied to the issuing publication even when two generations use the same bytes.
pub struct Prefetched {
    owner: Weak<ServingTemplate>,
    mapping: Box<dyn ReservedMapping>,
}

impl Prefetched {
    /// Linear memory relinquished when this reserved mapping is released.
    pub fn memory_len(&self) -> usize {
        self.mapping.memory_len()
    }
}

impl ServingTemplate {
    /// Freeze the verified policy and source associated with an executable.
    pub fn prepared(
        lease: TemplateLease<Arc<ActivationImage>>,
    ) -> Result<ExecutableLease, ArtifactError> {
        let template = lease.image.template();
        let manifest = template.inner.manifest.ok_or(ArtifactError::Corrupt)?;
        if manifest.sha256 != lease.reference.manifest_sha256
            || manifest.module != template.identity()
            || template.has_initialize()
        {
            return Err(ArtifactError::Corrupt);
        }
        if lease.reference.runtime.digest().ok() != Some(manifest.identity.runtime_profile) {
            return Err(ArtifactError::Incompatible);
        }
        Ok(Self::seal(lease, |image| image))
    }

    #[cfg(feature = "local-debug")]
    pub(in crate::wasm_sandbox) fn debug(
        lease: TemplateLease<Arc<crate::wasm_sandbox::store::debug::DebugProgram>>,
    ) -> ExecutableLease {
        Self::seal(lease, |image| image)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fixture(lease: TemplateLease<Arc<dyn InstanceSource>>) -> ExecutableLease {
        Self::seal(lease, |source| source)
    }

    fn seal<I>(
        lease: TemplateLease<I>,
        source: impl FnOnce(I) -> Arc<dyn InstanceSource>,
    ) -> ExecutableLease {
        let TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier,
            image,
        } = lease;
        let image = Arc::new(Self {
            reference: reference.clone(),
            owner: owner.clone(),
            policy: policy.clone(),
            tier,
            source: source(image),
        });
        TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier,
            image,
        }
    }

    pub fn revision(&self) -> &Revision {
        &self.reference.revision
    }

    #[cfg(feature = "local-debug")]
    pub fn requires_debug_session(&self) -> bool {
        self.source.requires_debug_session()
    }

    /// Check the provider response against the requested deployment and
    /// its sealed authority. Repeated on restore for the exact reservation.
    pub fn verify_for(
        lease: &ExecutableLease,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<(), ArtifactError> {
        lease.verify(revision, runtime)?;
        let program = &lease.image;
        if program.reference != lease.reference
            || program.policy != lease.policy
            || program.owner != lease.owner
            || program.tier != lease.tier
            || program.source.module() != program.revision()
        {
            return Err(ArtifactError::Corrupt);
        }
        Ok(())
    }

    pub(in crate::wasm_sandbox) fn verify(lease: &ExecutableLease) -> Result<(), ActivationError> {
        let program = &lease.image;
        Self::verify_for(lease, program.revision(), &program.reference.runtime)
            .map_err(|e| ActivationError::Corrupt(e.into()))?;
        program
            .source
            .check_compatibility(program.policy.memory_max_bytes())
    }

    pub fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.source.warm_page_cache()
    }

    pub fn prefetch(lease: &ExecutableLease) -> Result<Option<Prefetched>, ActivationError> {
        Self::verify(lease)?;
        #[cfg(feature = "local-debug")]
        if lease.image.requires_debug_session() {
            return Err(ActivationError::Incompatible);
        }
        lease
            .image
            .source
            .map_activation(lease.policy.memory_limit())
            .map(|mapping| {
                mapping.map(|mapping| Prefetched {
                    owner: Arc::downgrade(&lease.image),
                    mapping,
                })
            })
            .map_err(ActivationError::classify)
    }

    pub(in crate::wasm_sandbox) fn restore(
        self: &Arc<Self>,
        mapping: Option<Prefetched>,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Box<dyn StoreBackend + Send>, ActivationError> {
        let result = match mapping {
            Some(prefetch) if std::ptr::eq(prefetch.owner.as_ptr(), Arc::as_ptr(self)) => {
                prefetch.mapping.activate(bindings)
            }
            Some(_) => {
                return Err(ActivationError::Corrupt(anyhow::anyhow!(
                    "mapping belongs to another publication"
                )))
            }
            None => self.source.activate(bindings),
        };
        result.map_err(ActivationError::classify)
    }
}
