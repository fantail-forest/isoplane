use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use isoplane_sandbox::wasm_sandbox::PreparedTemplate;
use {
    super::{CaptureError, FixturePlan, FixtureSettings},
    isoplane_contracts::identity::RuntimeVersion,
    isoplane_sandbox::wasm_sandbox::{
        BaselineRequest, ModuleInput, PreparationStatistics, RuntimeImage,
    },
};
use {
    isoplane_runtime_build::baseline::NativeStorage,
    isoplane_sandbox::wasm_sandbox::{
        testing::TemplateImage, GuestFiles, RestoredImage, WasmSandbox,
    },
};

/// An application prepared as a layer over the shared runtime's baseline,
/// with that baseline. Clones share both.
#[derive(Clone)]
pub struct Application {
    /// What the application's initialization reported.
    pub initialized: Arc<PreparationStatistics>,
    baseline: Baseline,
    layer: Arc<PreparedTemplate>,
}

impl Application {
    /// What the runtime's own initialization reported when its baseline was
    /// prepared.
    pub fn runtime_initialized(&self) -> &PreparationStatistics {
        self.baseline.initialized()
    }

    /// The application's template in `engine`, as a node loads it: the
    /// baseline, then the application's layer over it.
    pub fn load(&self, engine: &WasmSandbox) -> TemplateImage {
        let storage = std::env::temp_dir();
        let base = self.baseline.load(engine);
        engine
            .restore_capture(&self.layer, Some(&base), &storage)
            .unwrap_or_else(|error| {
                panic!("the application must load over its baseline: {error:#}")
            })
            .into_fixture()
    }
}

/// The shared runtime Task built, prepared as a baseline. Clones share it.
#[derive(Clone)]
pub struct Baseline(Arc<PreparedBaseline>);

struct PreparedBaseline {
    product: PreparedTemplate,
    initialized: PreparationStatistics,
}

impl Baseline {
    /// Prepares the baseline `request` derives, compiling the runtime
    /// through `cache`. Panics if the runtime does not prepare.
    pub fn prepare(request: &BaselineRequest, cache: &NativeStorage) -> Self {
        on_its_own_thread(|| {
            // Independent baselines share the compiled runtime's one initialization
            // slot. Wait for it outside the caller's possibly paused test runtime.
            let builder = isoplane_runtime_build::baseline::BaselinePreparation::new(cache);
            let prepared = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("baseline preparation runtime")
                .block_on(builder.build(request.clone()))
                .unwrap_or_else(|error| {
                    panic!("the shared runtime must prepare as a baseline: {error:?}")
                });
            let identity = request.source.identity().expect("the baseline's identity");
            let product = prepared
                .baseline
                .engine()
                .decode_capture(&prepared.product, identity, None)
                .expect("the runtime baseline must decode");
            Self(Arc::new(PreparedBaseline {
                product,
                initialized: prepared.product.initialized,
            }))
        })
    }

    /// What the runtime's own initialization reported.
    pub fn initialized(&self) -> &PreparationStatistics {
        &self.0.initialized
    }

    /// Prepares `request`'s application as a layer over this baseline.
    /// Returns the error from preparing the layer; a baseline that does not
    /// load for `request`'s engine panics.
    pub fn prepare_application(&self, request: &FixturePlan) -> Result<Application, CaptureError> {
        on_its_own_thread(|| {
            let engine = Arc::new(
                WasmSandbox::new(request.engine.clone()).expect("the request's engine must start"),
            );
            let runtime =
                RuntimeImage::loaded(Arc::clone(&engine), self.load(&engine), &request.baseline())
                    .expect("the runtime baseline must still run the application's initializer");
            let captured = tempfile::tempdir().expect("a directory for captured state");
            let application = request.over(&runtime, captured.path())?;
            let identity = request.identity().expect("the application's identity");
            let (output, _) = application.into_parts();
            let layer = engine
                .decode_capture(&output, identity, Some(runtime.restored()))
                .expect("the application's layer must decode over its baseline");
            Ok(Application {
                initialized: Arc::new(output.initialized),
                baseline: self.clone(),
                layer: Arc::new(layer),
            })
        })
    }

    fn load(&self, engine: &WasmSandbox) -> RestoredImage {
        engine
            .restore_capture(&self.0.product, None, &std::env::temp_dir())
            .unwrap_or_else(|error| panic!("the runtime baseline must load: {error:#}"))
    }
}

fn runtime() -> &'static ModuleInput {
    static RUNTIME: OnceLock<ModuleInput> = OnceLock::new();
    RUNTIME.get_or_init(|| ModuleInput::new(&isoplane_fixtures::mono_runtime()))
}

/// The request for `application_files` as an application on the shared
/// runtime Task built, for a node serving `platform_files` on the engine
/// [`crate::engine_configuration`] describes: the default limits and
/// initialization budgets, no settings and no network.
pub fn request(application_files: GuestFiles, platform_files: GuestFiles) -> FixturePlan {
    FixturePlan {
        engine: crate::engine_configuration(platform_files),
        application_files,
        runtime: RuntimeVersion::SharedRuntime {
            sdk_version: isoplane_fixtures::release_version(),
        },
        memory_limit: isoplane_contracts::config::GuestMemoryBytes::default(),
        guest_memory_bytes: None,
        validation_limits: Default::default(),
        initialization: FixtureSettings::new(b"{}".to_vec()),
        module: runtime().clone(),
    }
}

/// Prepares `request`'s application as a layer over the shared runtime's
/// baseline, which every request deriving the same one shares. Returns the
/// error from preparing the layer; a fixture that cannot be set up panics.
pub fn prepare(request: &FixturePlan) -> Result<Application, CaptureError> {
    shared_baseline(request).prepare_application(request)
}

/// The baseline `request` derives, prepared by the first caller that wants
/// it from the compilation Task made of the runtime.
fn shared_baseline(request: &FixturePlan) -> Baseline {
    type Key = ([u8; 32], [u8; 32], [u8; 32]);
    type Baselines = parking_lot::Mutex<HashMap<Key, Arc<OnceLock<Baseline>>>>;
    static BASELINES: OnceLock<Baselines> = OnceLock::new();
    let wanted = request.baseline();
    let identity = wanted.source.identity().expect("the baseline's identity");
    let prepared = BASELINES
        .get_or_init(Default::default)
        .lock()
        .entry((
            identity.input_hash,
            identity.runtime_profile,
            identity.initialization_hash,
        ))
        .or_default()
        .clone();
    prepared
        .get_or_init(|| Baseline::prepare(&wanted, &isoplane_fixtures::compiled_runtime_cache()))
        .clone()
}

/// Preparation starts a runtime of its own to drive initialization's network,
/// which a thread already inside a test's runtime may not do.
fn on_its_own_thread<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(work)
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
