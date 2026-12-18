//! Immutable image selection. A reader retains its acquired backing while
//! a later restore can obtain a fresh mapping of the same publication.
use super::{RestoredImage, TemplateImage};
use crate::wasm_sandbox::{api::ActivationError, runtime::StoreRuntime};
use isoplane_contracts::identity::Revision;
use isoplane_providers::artifact_manager::{ArtifactError, TemplateLease};
use parking_lot::RwLock;
use std::sync::Arc;

/// A reload produced a different template for the registered module.
#[derive(Debug, thiserror::Error)]
#[error("reloading module {module} produced a different template")]
pub struct ReloadedTemplateDiffers {
    pub module: Revision,
}

/// Loads a module's template again from controlled local compiler output.
pub type ImageReload = Box<dyn Fn() -> anyhow::Result<RestoredImage> + Send + Sync>;

type Reload = Box<dyn Fn() -> anyhow::Result<TemplateImage> + Send + Sync>;

pub(in crate::wasm_sandbox) struct PublishedImage {
    revision: Revision,
    backing: RwLock<Arc<TemplateImage>>,
    reload: Option<Reload>,
}

impl PublishedImage {
    /// Only the format reader issues RestoredImage. Keep the original
    /// authority with the backing through verification and every reload.
    pub(in crate::wasm_sandbox) fn bind(
        lease: TemplateLease<RestoredImage>,
        reload: Option<ImageReload>,
    ) -> Result<TemplateLease<Self>, ArtifactError> {
        let TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier,
            image,
        } = lease;
        let origin = image.template.inner.origin.ok_or(ArtifactError::Corrupt)?;
        if origin.sha256 != reference.manifest_sha256
            || origin.module != image.identity()
            || image.has_initialize()
        {
            return Err(ArtifactError::Corrupt);
        }
        if reference.runtime.digest().ok() != Some(image.prepared_identity().runtime_profile) {
            return Err(ArtifactError::Incompatible);
        }
        let image = Self {
            revision: reference.revision.clone(),
            backing: RwLock::new(Arc::new(image.template)),
            reload: reload
                .map(|load| -> Reload { Box::new(move || load().map(|image| image.template)) }),
        };
        Ok(TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier,
            image,
        })
    }

    pub(in crate::wasm_sandbox) fn revision(&self) -> &Revision {
        &self.revision
    }

    pub(in crate::wasm_sandbox) fn check(
        &self,
        runtime: &StoreRuntime,
        memory_limit: u64,
    ) -> Result<(), ActivationError> {
        let template = self.backing.read();
        template.check_engine(runtime)?;
        if template.inner.image.len() as u64 > memory_limit {
            return Err(ActivationError::MemoryLimit);
        }
        Ok(())
    }

    pub(in crate::wasm_sandbox) fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.backing.read().warm_page_cache()
    }

    /// The write lock serializes recovery. A concurrent successful refresh
    /// satisfies every waiter on this publication.
    pub(in crate::wasm_sandbox) fn acquire(
        &self,
        runtime: &StoreRuntime,
    ) -> anyhow::Result<Arc<TemplateImage>> {
        let template = self.backing.read().clone();
        let Some(reload) = self.reload.as_ref().filter(|_| template.storage_failed()) else {
            return Ok(template);
        };
        let mut current = self.backing.write();
        if !current.storage_failed() {
            return Ok(current.clone());
        }
        let reloaded = Arc::new(reload()?);
        if reloaded.hash != current.hash || reloaded.inner.origin != current.inner.origin {
            return Err(ReloadedTemplateDiffers {
                module: self.revision.clone(),
            }
            .into());
        }
        reloaded.check_engine(runtime)?;
        if reloaded.storage_failed() {
            return Err(crate::wasm_sandbox::BackingFault.into());
        }
        tracing::info!(module = %self.revision, "template reloaded after its storage failed");
        *current = reloaded.clone();
        Ok(reloaded)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn fixture(
        template: TemplateImage,
        revision: Revision,
        reload: Option<Reload>,
    ) -> Self {
        Self {
            revision,
            backing: RwLock::new(Arc::new(template)),
            reload,
        }
    }
}
