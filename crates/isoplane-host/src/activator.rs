use std::sync::Arc;

use isoplane_engine::{
    HostBindings, Instance, InstanceOps, IsoplaneEngine, MemoryImage, ModuleHash, Template,
};

use crate::pool::Activator;
use crate::ModuleId;

/// A reload produced a template other than the one it replaces, whose
/// hibernation deltas it could not restore.
#[derive(Debug, thiserror::Error)]
#[error("reloading module {module} produced a different template")]
pub struct ReloadedTemplateDiffers {
    pub module: ModuleId,
}

/// Loads a module's template again from controlled local compiler output.
pub type TemplateReload = Box<dyn Fn() -> crate::Result<Template> + Send + Sync>;

/// Called once before a live candidate serves its first dispatch. Pool exhaustion
/// leaves the callback pending for the next ordinary activation attempt.
pub type FirstActivation = Box<dyn FnOnce(Option<&anyhow::Error>) -> anyhow::Result<()> + Send>;

enum FirstAttempt {
    Pending(FirstActivation),
    Ready,
    Failed,
}

pub struct EngineActivator {
    engine: Arc<IsoplaneEngine>,
    template: parking_lot::RwLock<Arc<Template>>,
    module: ModuleId,
    reload: Option<TemplateReload>,
    first: Option<parking_lot::Mutex<FirstAttempt>>,
}

impl EngineActivator {
    pub fn new(engine: Arc<IsoplaneEngine>, template: Template, module: ModuleId) -> Self {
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
        engine: Arc<IsoplaneEngine>,
        template: Template,
        module: ModuleId,
        reload: TemplateReload,
    ) -> Self {
        Self {
            reload: Some(reload),
            ..Self::new(engine, template, module)
        }
    }

    /// Defers live candidate activation until a dispatch acquires an instance.
    pub fn on_first_activation(mut self, callback: FirstActivation) -> Self {
        self.first = Some(parking_lot::Mutex::new(FirstAttempt::Pending(callback)));
        self
    }

    pub(crate) fn activate_raw(&self, bindings: Box<dyn HostBindings>) -> crate::Result<Instance> {
        self.engine.activate(&*self.current()?, bindings)
    }

    pub fn template(&self) -> Arc<Template> {
        self.template.read().clone()
    }

    /// The template to activate, reloaded first if its storage has failed.
    fn current(&self) -> crate::Result<Arc<Template>> {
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

impl Activator for EngineActivator {
    fn map_activation(
        &self,
        memory_limit_bytes: isoplane_abi::config::GuestMemoryBytes,
    ) -> crate::Result<Option<Box<dyn isoplane_engine::DormantInstance>>> {
        if self.first.is_some() {
            return Ok(None);
        }
        self.engine
            .map_activation(&*self.current()?, memory_limit_bytes)
    }
    fn module(&self) -> &ModuleId {
        &self.module
    }
    fn module_hash(&self) -> ModuleHash {
        self.template.read().hash
    }
    fn abi_rev(&self) -> u32 {
        self.template.read().abi_rev
    }
    fn template_image(&self) -> Arc<MemoryImage> {
        self.template.read().memory_image_arc()
    }
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.template.read().warm_page_cache()
    }
    fn snapshot_size_bound(&self, max_memory_bytes: u64) -> anyhow::Result<u64> {
        isoplane_hibernate::local::size_bound(isoplane_hibernate::local::SnapshotShape {
            max_memory_bytes: max_memory_bytes.min(self.engine.configuration().max_memory_bytes),
            mutable_globals: self.template.read().mutable_global_count(),
        })
    }
    fn activate(
        &self,
        bindings: Box<dyn HostBindings>,
    ) -> anyhow::Result<Box<dyn InstanceOps + Send>> {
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
            .is_err_and(|e| e.is::<isoplane_engine::PoolConcurrencyLimitError>())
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
    use isoplane_engine::EngineConfig;

    #[test]
    fn reservation_uses_the_engine_ceiling_and_the_templates_mutable_globals() {
        let engine = Arc::new(
            IsoplaneEngine::new(EngineConfig {
                max_instances: 2,
                max_memory_bytes: 2 << 20,
                guard_size_bytes: 64 << 20,
                ..EngineConfig::default()
            })
            .expect("engine must initialize"),
        );
        let module = wat::parse_str(
            r#"(module
            (memory (export "memory") 1)
            (global (export "counter") (mut i64) (i64.const 0))
            (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 0))
            (func (export "isoplane_handle") (param i32 i32) (result i64) (i64.const 0))
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#,
        )
        .expect("guest must parse");
        let activator = engine
            .load_template(&module)
            .map(|template| EngineActivator::new(engine, template, ModuleId::new("bound", "v1")))
            .expect("guest must load");
        let expected =
            isoplane_hibernate::local::size_bound(isoplane_hibernate::local::SnapshotShape {
                max_memory_bytes: 2 << 20,
                mutable_globals: 1,
            })
            .expect("engine-limited snapshot must fit");
        assert_eq!(
            activator
                .snapshot_size_bound(4 << 20)
                .expect("reservation must fit"),
            expected,
            "reservation must include mutable globals and the engine's enforced memory ceiling"
        );
        let smaller = activator
            .snapshot_size_bound(1 << 20)
            .expect("smaller admission must fit");
        assert!(
            smaller < expected,
            "a smaller per-instance memory ceiling must reduce the reservation"
        );
    }

    #[cfg(target_os = "linux")]
    struct Unused;

    #[cfg(target_os = "linux")]
    impl HostBindings for Unused {
        fn begin_slice(&mut self) {}
        fn end_slice(&mut self) {}
        fn call_future(&mut self, _: isoplane_engine::ImportCall<'_>) -> u64 {
            panic!("a refused activation must not run the guest")
        }

        fn call_sync(&mut self, _: isoplane_engine::ImportCall<'_>) -> i64 {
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
        use isoplane_engine::prepared::PreparedIdentity;
        let engine = Arc::new(
            IsoplaneEngine::new(EngineConfig {
                max_instances: 2,
                max_memory_bytes: 2 << 20,
                guard_size_bytes: 64 << 20,
                ..EngineConfig::default()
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
                isoplane_engine::PlatformFiles::default(),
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
            .page_eq(0, &[0; isoplane_engine::PAGE]);
        assert!(
            template.storage_failed(),
            "the fixture must fail the template's storage"
        );
        let other = engine.clone();
        let activator = EngineActivator::reloading(
            engine.clone(),
            template,
            ModuleId::new("reloaded", "v1"),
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
