use crate::wasm_sandbox::{runtime::StoreRuntime, ReservedMapping};
use std::sync::Arc;

use crate::wasm_sandbox::{MappedState, PlatformServices, TemplateImage, WasmSandbox};

#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::StoreBackend;

/// A harness may supply its own store in place of a published image.
#[cfg(any(test, feature = "test-util"))]
pub trait InstanceSource: Send + Sync + 'static {
    fn check_compatibility(
        &self,
        _memory_limit: u64,
    ) -> Result<(), super::super::api::ActivationError> {
        Ok(())
    }

    /// Raw debugger code must never be admitted as an ordinary artifact.
    #[cfg(feature = "local-debug")]
    fn requires_debug_session(&self) -> bool {
        false
    }

    /// Pre-map one captured instance at registration when supported.
    fn map_activation(
        &self,
        _memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<crate::wasm_sandbox::ReservedMapping>>> {
        Ok(None)
    }
    fn module(&self) -> &Revision;

    /// Brings the template's working set into the page cache, so instances
    /// activated from it fault in memory rather than storage. An activator
    /// with no template files has nothing to warm.
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn activate(
        &self,
        bindings: Box<dyn crate::wasm_sandbox::PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>>;
}

use isoplane_contracts::identity::Revision;

/// A reload produced a different template for the registered module.
#[derive(Debug, thiserror::Error)]
#[error("reloading module {module} produced a different template")]
pub struct ReloadedTemplateDiffers {
    pub module: Revision,
}

/// Loads a module's template again from controlled local compiler output.
pub type ImageReload = Box<dyn Fn() -> anyhow::Result<super::RestoredImage> + Send + Sync>;

type Reload = Box<dyn Fn() -> anyhow::Result<TemplateImage> + Send + Sync>;

/// The immutable execution backing for one revision. Activation does no
/// selection, configuration lookup or route publication.
pub struct ActivationImage {
    runtime: Arc<StoreRuntime>,
    template: parking_lot::RwLock<Arc<TemplateImage>>,
    module: Revision,
    reload: Option<Reload>,
}

impl ActivationImage {
    pub fn new(engine: Arc<WasmSandbox>, template: TemplateImage, module: Revision) -> Self {
        Self {
            runtime: engine.stores().clone(),
            template: parking_lot::RwLock::new(Arc::new(template)),
            module,
            reload: None,
        }
    }

    /// An activator that loads its template again through `reload` once a read
    /// of the template's mapped storage has failed, rather than refusing every
    /// later activation.
    pub fn reloading(
        engine: Arc<WasmSandbox>,
        template: TemplateImage,
        module: Revision,
        reload: Reload,
    ) -> Self {
        Self {
            reload: Some(reload),
            ..Self::new(engine, template, module)
        }
    }

    /// Restore with the supplied platform. Debug startup wraps the uninitialized
    /// store before submitting the first accounted invocation.
    pub(super) fn map(&self, bindings: Box<dyn PlatformServices>) -> anyhow::Result<MappedState> {
        self.current()?
            .map(&self.runtime, super::MapAccess::Serving(bindings))
    }

    pub fn template(&self) -> Arc<TemplateImage> {
        self.template.read().clone()
    }

    /// The template to activate, reloaded first if its storage has failed.
    fn current(&self) -> anyhow::Result<Arc<TemplateImage>> {
        let template = self.template();
        let Some(reload) = self.reload.as_ref().filter(|_| template.storage_failed()) else {
            return Ok(template);
        };
        let mut current = self.template.write();
        if !current.storage_failed() {
            return Ok(current.clone());
        }
        let reloaded = Arc::new(reload()?);
        if reloaded.hash != current.hash || reloaded.inner.origin != current.inner.origin {
            return Err(ReloadedTemplateDiffers {
                module: self.module.clone(),
            }
            .into());
        }
        reloaded.check_engine(&self.runtime)?;
        if reloaded.storage_failed() {
            return Err(crate::wasm_sandbox::BackingFault.into());
        }
        tracing::info!(module = %self.module, "template reloaded after its storage failed");
        *current = reloaded.clone();
        Ok(reloaded)
    }
}

impl ActivationImage {
    pub(super) fn check_compatibility(
        &self,
        memory_limit: u64,
    ) -> Result<(), super::super::api::ActivationError> {
        use super::super::api::ActivationError;
        let template = self.template();
        template.check_engine(&self.runtime)?;
        if template.inner.image.len() as u64 > memory_limit {
            return Err(ActivationError::MemoryLimit);
        }
        Ok(())
    }

    pub(super) fn map_activation(
        &self,
        memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<crate::wasm_sandbox::ReservedMapping>>> {
        let template = self.current()?;
        ReservedMapping::reserve(&self.runtime, &template, memory_limit_bytes)
    }
    pub(super) fn module(&self) -> &Revision {
        &self.module
    }
    pub(super) fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.template.read().warm_page_cache()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl InstanceSource for ActivationImage {
    fn check_compatibility(
        &self,
        memory_limit: u64,
    ) -> Result<(), super::super::api::ActivationError> {
        self.check_compatibility(memory_limit)
    }
    fn map_activation(
        &self,
        memory: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<crate::wasm_sandbox::ReservedMapping>>> {
        self.map_activation(memory)
    }
    fn module(&self) -> &Revision {
        self.module()
    }
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.warm_page_cache()
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        Ok(Box::new(self.map(bindings)?))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::wasm_sandbox::SandboxProfile;

    struct Unused;

    impl PlatformServices for Unused {
        fn begin_slice(&mut self) {}
        fn end_slice(&mut self) {}
        fn call_future(&mut self, _: crate::wasm_sandbox::GuestImport<'_>) -> u64 {
            panic!("a refused activation must not run the guest")
        }

        fn call_sync(&mut self, _: crate::wasm_sandbox::GuestImport<'_>) -> i64 {
            panic!("a refused activation must not run the guest")
        }

        fn slice_clock_ms(&self) -> u64 {
            0
        }
    }

    fn guest(marker: i32) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(module
            (memory (export "memory") 1)
            (data (i32.const 64) "\{marker:02x}")
            (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 0))
            (func (export "isoplane_handle") (param i32 i32) (result i64) (i64.const 0))
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#
        ))
        .expect("guest must parse")
    }

    #[test]
    fn a_reload_that_yields_a_different_template_is_refused() {
        use crate::wasm_sandbox::image::format::PreparedIdentity;
        let engine = Arc::new(
            WasmSandbox::new(SandboxProfile {
                max_instances: 2,
                max_memory_bytes: 2 << 20,
                guard_size_bytes: 64 << 20,
                ..SandboxProfile::default()
            })
            .expect("engine must initialize"),
        );
        let identity = PreparedIdentity {
            input_hash: [1; 32],
            runtime_profile: [2; 32],
            initialization_hash: [3; 32],
        };

        let directory = tempfile::tempdir().expect("artifact directory");
        let path = directory.path().join("version");
        engine
            .prepare_template_with_files(
                &guest(1),
                identity,
                crate::wasm_sandbox::GuestFiles::default(),
            )
            .expect("prepare")
            .publish(&path)
            .expect("publish");
        // SAFETY: this engine compiled the artifact into this private directory.
        // Native code and state stay unchanged. Only whole baseline pages are
        // lost; the Linux read watch contains that fault and marks the template
        // failed before any guest execution below.
        let template = unsafe {
            engine.restore_image(
                &path,
                crate::wasm_sandbox::ImageSelection::Inputs {
                    identity,
                    base: None,
                },
                &[],
            )
        }
        .expect("map the template");
        isoplane_test_support::mapped_backing::truncate(&path.join("baseline.bin"));
        template
            .fixture()
            .memory_image_arc()
            .page_eq(0, &[0; crate::wasm_sandbox::image::IMAGE_PAGE_BYTES]);
        assert!(
            template.storage_failed(),
            "the fixture must fail the template's storage"
        );
        let other = engine.clone();
        let activator = ActivationImage::reloading(
            engine.clone(),
            template.into_fixture(),
            Revision::new("reloaded", "v1"),
            Box::new(move || other.load_template(&guest(2))),
        );
        let refused = match activator.activate(Box::new(Unused)) {
            Ok(_) => panic!("a reload must not swap in another module's template"),
            Err(error) => error,
        };
        assert!(
            refused.is::<ReloadedTemplateDiffers>(),
            "the refusal must name the mismatched reload: {refused:#}"
        );
        assert!(activator.activate(Box::new(Unused)).is_err());
    }
}
