//! An installed or project image is bound to one trusted publication.
//! No adapter outside this sandbox receives a mutable store or mapping.
#[cfg(any(test, feature = "test-util"))]
use super::InstanceSource;
use super::{ActivationImage, ImageReload, RestoredImage};
use crate::wasm_sandbox::{
    api::{ActivationError, ExecutableLease},
    store::ResidentGuest,
    PlatformServices, ReservedMapping,
};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, Revision, RuntimeVersion},
    lifecycle::TemplateReference,
};
use isoplane_providers::artifact_manager::{ArtifactError, TemplateLease};
use std::sync::{Arc, Weak};

/// A published application can only restore from a capture. A session
/// capability can only start a local debug store.
enum Program {
    Prepared(Arc<ActivationImage>),
    #[cfg(feature = "local-debug")]
    Debug(Arc<crate::wasm_sandbox::store::debug::DebugProgram>),
    #[cfg(any(test, feature = "test-util"))]
    Fixture(Arc<dyn InstanceSource>),
}

impl Program {
    fn module(&self) -> &Revision {
        match self {
            Self::Prepared(image) => image.module(),
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => debug.revision(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture(source) => source.module(),
        }
    }
}

pub struct ServingTemplate {
    reference: TemplateReference,
    policy: AppManifest,
    owner: String,
    tier: CodeTier,
    source: Program,
}

/// Tied to the issuing publication even when two generations use the same bytes.
pub struct Prefetched {
    owner: Weak<ServingTemplate>,
    mapping: Box<ReservedMapping>,
}

impl Prefetched {
    /// Linear memory relinquished when this reserved mapping is released.
    pub fn memory_len(&self) -> usize {
        self.mapping.memory_len()
    }
}

impl ServingTemplate {
    /// Bind the verified image and its reload source to this publication.
    /// The provider controls durable storage. The sandbox owns activation
    /// and accepts recovery only from the same publication and engine.
    pub fn prepared(
        lease: TemplateLease<RestoredImage>,
        engine: Arc<crate::wasm_sandbox::WasmSandbox>,
        reload: Option<ImageReload>,
    ) -> Result<ExecutableLease, ArtifactError> {
        let image = &lease.image;
        let origin = image.template.inner.origin.ok_or(ArtifactError::Corrupt)?;
        if origin.sha256 != lease.reference.manifest_sha256
            || origin.module != image.identity()
            || image.has_initialize()
        {
            return Err(ArtifactError::Corrupt);
        }
        if lease.reference.runtime.digest().ok() != Some(image.prepared_identity().runtime_profile)
        {
            return Err(ArtifactError::Incompatible);
        }
        let revision = lease.reference.revision.clone();
        Ok(Self::seal(lease, |image| {
            let source = match reload {
                Some(restore) => ActivationImage::reloading(
                    engine,
                    image.template,
                    revision,
                    Box::new(move || restore().map(|verified| verified.template)),
                ),
                None => ActivationImage::new(engine, image.template, revision),
            };
            Program::Prepared(Arc::new(source))
        }))
    }

    #[cfg(feature = "local-debug")]
    pub(in crate::wasm_sandbox) fn debug(
        lease: TemplateLease<Arc<crate::wasm_sandbox::store::debug::DebugProgram>>,
    ) -> ExecutableLease {
        Self::seal(lease, Program::Debug)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fixture(lease: TemplateLease<Arc<dyn InstanceSource>>) -> ExecutableLease {
        Self::seal(lease, Program::Fixture)
    }

    fn seal<I>(lease: TemplateLease<I>, source: impl FnOnce(I) -> Program) -> ExecutableLease {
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
        match &self.source {
            Program::Prepared(_) => false,
            Program::Debug(_) => true,
            #[cfg(any(test, feature = "test-util"))]
            Program::Fixture(source) => source.requires_debug_session(),
        }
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
        let limit = program.policy.memory_max_bytes();
        match &program.source {
            Program::Prepared(source) => source.check_compatibility(limit),
            #[cfg(feature = "local-debug")]
            Program::Debug(_) => Ok(()),
            #[cfg(any(test, feature = "test-util"))]
            Program::Fixture(source) => source.check_compatibility(limit),
        }
    }

    pub fn warm_page_cache(&self) -> anyhow::Result<()> {
        match &self.source {
            Program::Prepared(source) => source.warm_page_cache(),
            #[cfg(feature = "local-debug")]
            Program::Debug(_) => Ok(()),
            #[cfg(any(test, feature = "test-util"))]
            Program::Fixture(source) => source.warm_page_cache(),
        }
    }

    pub fn prefetch(lease: &ExecutableLease) -> Result<Option<Prefetched>, ActivationError> {
        Self::verify(lease)?;
        let limit = lease.policy.memory_limit();
        let mapping = match &lease.image.source {
            Program::Prepared(source) => source.map_activation(limit),
            #[cfg(feature = "local-debug")]
            Program::Debug(_) => return Err(ActivationError::Incompatible),
            #[cfg(any(test, feature = "test-util"))]
            Program::Fixture(source) => {
                #[cfg(feature = "local-debug")]
                if source.requires_debug_session() {
                    return Err(ActivationError::Incompatible);
                }
                source.map_activation(limit)
            }
        }
        .map_err(ActivationError::classify)?;
        Ok(mapping.map(|mapping| Prefetched {
            owner: Arc::downgrade(&lease.image),
            mapping,
        }))
    }

    pub(in crate::wasm_sandbox) fn restore(
        self: &Arc<Self>,
        mapping: Option<Prefetched>,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<ResidentGuest, ActivationError> {
        if let Some(prefetch) = mapping {
            if !std::ptr::eq(prefetch.owner.as_ptr(), Arc::as_ptr(self)) {
                return Err(ActivationError::Corrupt(anyhow::anyhow!(
                    "mapping belongs to another publication"
                )));
            }
            return prefetch
                .mapping
                .activate(bindings)
                .map(ResidentGuest::Prepared)
                .map_err(ActivationError::classify);
        }
        match &self.source {
            Program::Prepared(source) => source
                .map(bindings)
                .map(Box::new)
                .map(ResidentGuest::Prepared),
            #[cfg(feature = "local-debug")]
            Program::Debug(_) => return Err(ActivationError::Incompatible),
            #[cfg(any(test, feature = "test-util"))]
            Program::Fixture(source) => source.activate(bindings).map(ResidentGuest::Fixture),
        }
        .map_err(ActivationError::classify)
    }

    #[cfg(feature = "local-debug")]
    pub(in crate::wasm_sandbox) fn start_debugger(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<ResidentGuest, ActivationError> {
        match &self.source {
            Program::Debug(source) => source.open(bindings).map(ResidentGuest::Debug),
            #[cfg(any(test, feature = "test-util"))]
            Program::Fixture(source) if source.requires_debug_session() => {
                source.activate(bindings).map(ResidentGuest::Fixture)
            }
            _ => return Err(ActivationError::Incompatible),
        }
        .map_err(ActivationError::classify)
    }
}
