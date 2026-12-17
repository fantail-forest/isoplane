#[cfg(feature = "local-debug")]
pub(super) mod debug;

use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::{
    PlatformServices, StoreBackend, TemplateImage, UnsharedStore, WasmSandbox,
};

use crate::execution_engine::instances::idle::InstanceFactory;
use isoplane_contracts::identity::Revision;

/// A reload produced a different template for the registered module.
#[derive(Debug, thiserror::Error)]
#[error("reloading module {module} produced a different template")]
pub struct ReloadedTemplateDiffers {
    pub module: Revision,
}

/// Loads a module's template again from controlled local compiler output.
pub type TemplateReload = Box<dyn Fn() -> anyhow::Result<TemplateImage> + Send + Sync>;

/// Called once before a live candidate serves its first dispatch. Pool exhaustion
/// leaves the callback pending for the next ordinary activation attempt.
pub type ActivationDecision = Box<dyn FnOnce(Option<&anyhow::Error>) -> anyhow::Result<()> + Send>;

enum FirstAttempt {
    Pending(ActivationDecision),
    Ready,
    Failed,
}

pub struct SandboxTemplate {
    engine: Arc<WasmSandbox>,
    template: parking_lot::RwLock<Arc<TemplateImage>>,
    module: Revision,
    reload: Option<TemplateReload>,
    first: Option<parking_lot::Mutex<FirstAttempt>>,
}

impl SandboxTemplate {
    pub fn new(engine: Arc<WasmSandbox>, template: TemplateImage, module: Revision) -> Self {
        Self {
            engine,
            template: parking_lot::RwLock::new(Arc::new(template)),
            module,
            reload: None,
            first: None,
        }
    }

    /// An activator that loads its template again through `reload` once a read
    /// of the template's mapped storage has failed, rather than refusing every
    /// later activation.
    pub fn reloading(
        engine: Arc<WasmSandbox>,
        template: TemplateImage,
        module: Revision,
        reload: TemplateReload,
    ) -> Self {
        Self {
            reload: Some(reload),
            ..Self::new(engine, template, module)
        }
    }

    /// Defers live candidate activation until a dispatch acquires an instance.
    pub fn on_first_activation(mut self, callback: ActivationDecision) -> Self {
        self.first = Some(parking_lot::Mutex::new(FirstAttempt::Pending(callback)));
        self
    }

    pub(crate) fn activate_raw(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<UnsharedStore> {
        self.engine.activate(&*self.current()?, bindings)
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
        if reloaded.hash != current.hash {
            return Err(ReloadedTemplateDiffers {
                module: self.module.clone(),
            }
            .into());
        }
        tracing::info!(module = %self.module, "template reloaded after its storage failed");
        *current = reloaded.clone();
        Ok(reloaded)
    }
}

impl InstanceFactory for SandboxTemplate {
    fn map_activation(
        &self,
        memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<dyn isoplane_sandbox::wasm_sandbox::ReservedMapping>>> {
        if self.first.is_some() {
            return Ok(None);
        }
        self.engine
            .map_activation(&*self.current()?, memory_limit_bytes)
    }
    fn module(&self) -> &Revision {
        &self.module
    }
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.template.read().warm_page_cache()
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        let Some(first) = &self.first else {
            return Ok(Box::new(self.activate_raw(bindings)?));
        };
        let mut state = first.lock();
        match *state {
            FirstAttempt::Ready => {
                drop(state);
                return Ok(Box::new(self.activate_raw(bindings)?));
            }
            FirstAttempt::Failed => anyhow::bail!("deployment failed its first activation"),
            FirstAttempt::Pending(_) => {}
        }
        let instance = self.activate_raw(bindings);
        if instance
            .as_ref()
            .is_err_and(|e| e.is::<isoplane_sandbox::wasm_sandbox::PoolConcurrencyLimitError>())
        {
            return Ok(Box::new(instance?));
        }
        let FirstAttempt::Pending(callback) = std::mem::replace(&mut *state, FirstAttempt::Failed)
        else {
            unreachable!()
        };
        callback(instance.as_ref().err())?;
        let instance = instance?;
        *state = FirstAttempt::Ready;
        Ok(Box::new(instance))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_sandbox::wasm_sandbox::SandboxProfile;

    #[cfg(target_os = "linux")]
    struct Unused;

    #[cfg(target_os = "linux")]
    impl PlatformServices for Unused {
        fn begin_slice(&mut self) {}
        fn end_slice(&mut self) {}
        fn call_future(&mut self, _: isoplane_sandbox::wasm_sandbox::GuestImport<'_>) -> u64 {
            panic!("a refused activation must not run the guest")
        }

        fn call_sync(&mut self, _: isoplane_sandbox::wasm_sandbox::GuestImport<'_>) -> i64 {
            panic!("a refused activation must not run the guest")
        }

        fn slice_clock_ms(&self) -> u64 {
            0
        }
    }

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reload_that_yields_a_different_template_is_refused() {
        use isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity;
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
                isoplane_sandbox::wasm_sandbox::GuestFileSystem::default(),
            )
            .expect("prepare")
            .publish(&path)
            .expect("publish");
        // SAFETY: this engine compiled the artifact into this private directory.
        // Native code and state stay unchanged. Only whole baseline pages are
        // lost; the Linux read watch contains that fault and marks the template
        // failed before any guest execution below.
        let template =
            unsafe { engine.load_prepared(&path, identity, &[]) }.expect("map the template");
        isoplane_test_support::mapped_backing::truncate(&path.join("baseline.bin"));
        template
            .memory_image_arc()
            .page_eq(0, &[0; isoplane_sandbox::wasm_sandbox::PAGE]);
        assert!(
            template.storage_failed(),
            "the fixture must fail the template's storage"
        );
        let other = engine.clone();
        let activator = SandboxTemplate::reloading(
            engine.clone(),
            template,
            Revision::new("reloaded", "v1"),
            Box::new(move || other.load_template(&guest(2))),
        );
        let activator = activator.on_first_activation(Box::new(|failure| {
            assert!(failure.unwrap().is::<ReloadedTemplateDiffers>());
            Ok(())
        }));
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
