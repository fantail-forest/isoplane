use isoplane_contracts::identity::DispatchId;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use super::bindings::{Recorder, TestBindings};
use isoplane_contracts::guest::invocation::{DispatchKind, GuestDispatch, HttpRequest};
pub use isoplane_fixtures::GuestRuntime;
use isoplane_sandbox::wasm_sandbox::{
    testing::{PrivateStore, StoreBackend, TemplateImage},
    Completion, RemainingBudget, SliceReport, WasmSandbox,
};
#[path = "managed.rs"]
mod managed;
pub use managed::probe_files;

/// Writes `mod $name { fn mono() {..} }` from one body,
/// so `cargo test mono` or `cargo test hashing::` select what to run.
#[macro_export]
macro_rules! in_mono_runtime {
    ($(fn $name:ident($runtime:ident: GuestRuntime) $body:block)*) => {
        $(
            mod $name {
                use super::*;

                #[test]
                fn mono() {
                    let $runtime = GuestRuntime::Mono;
                    $body
                }
            }
        )*
    };
}

/// A loaded fixture: the engine that compiled it and its template.
#[derive(Clone)]
pub struct Fixture {
    pub engine: &'static WasmSandbox,
    pub template: TemplateImage,
    /// The limit each activation's bindings give the guest, below the engine's ceiling, as a
    /// application's limit does; `None` leaves the engine's.
    pub memory_limit_bytes: Option<u64>,
}

type FixtureSlots = HashMap<(&'static str, GuestRuntime), &'static OnceLock<Fixture>>;

/// The shared runtime Task compiled, loaded once for every fixture in this binary on an engine
/// with room for all of their instances.
fn shared_runtime(runtime: GuestRuntime) -> &'static (WasmSandbox, TemplateImage) {
    static RUNTIME: OnceLock<(WasmSandbox, TemplateImage)> = OnceLock::new();
    let GuestRuntime::Mono = runtime;
    RUNTIME.get_or_init(|| {
        let engine = WasmSandbox::new(isoplane_fixtures::engine_config(64))
            .unwrap_or_else(|error| panic!("the fixture engine must initialize: {error:#}"));
        let template = isoplane_fixtures::load_compiled_runtime(&engine);
        (engine, template)
    })
}

/// The fixture `name` published for `runtime`, loaded once per test binary.
/// Building or loading it fails the calling test with the runtime named.
pub fn fixture(name: &'static str, runtime: GuestRuntime) -> &'static Fixture {
    static FIXTURES: OnceLock<Mutex<FixtureSlots>> = OnceLock::new();
    let fixture = {
        let mut fixtures = FIXTURES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *fixtures
            .entry((name, runtime))
            .or_insert_with(|| Box::leak(Box::new(OnceLock::new())))
    };
    fixture.get_or_init(|| {
        let (engine, template) = shared_runtime(runtime);
        let template = template
            .clone()
            .with_application_files(probe_files(name))
            .expect("bind managed probe to shared runtime");
        Fixture {
            engine,
            template,
            memory_limit_bytes: None,
        }
    })
}

impl Fixture {
    /// An instance with recording bindings whose entropy starts at `first_byte`.
    pub fn activate_with_entropy(&self, first_byte: u8) -> (PrivateStore, Recorder) {
        let recorder = Recorder::default();
        let mut bindings = TestBindings::new(recorder.clone());
        bindings.fill_byte = first_byte;
        bindings.memory_limit_bytes = self.memory_limit_bytes;
        let instance = self
            .engine
            .open_fixture(&self.template, Box::new(bindings))
            .expect("the fixture must activate");
        (instance, recorder)
    }

    /// An instance with recording bindings and the default entropy pattern.
    pub fn activate(&self) -> (PrivateStore, Recorder) {
        self.activate_with_entropy(TestBindings::new(Recorder::default()).fill_byte)
    }

    /// A second activation that resumes the state captured from `original`,
    /// the way a wake after a Store replacement does. `original` is consumed
    /// because its memory has been copied out.
    pub fn restore_from(
        &self,
        mut original: PrivateStore,
        first_byte: u8,
    ) -> (PrivateStore, Recorder) {
        let image = original
            .capture_mutable_state()
            .expect("a returned managed guest must be capturable");
        let memory = original.memory().to_vec();
        drop(original);
        let (mut restored, recorder) = self.activate_with_entropy(first_byte);
        restored
            .restore_mutable_state(&image)
            .expect("captured managed globals must restore");
        restored.memory().copy_from_slice(&memory);
        (restored, recorder)
    }
}

/// The guest's oldest unanswered `req_body_read` and the bytes that answer
/// it, which are empty at the end of the upload.
fn next_upload_read(recorder: &Recorder) -> Option<(u64, Vec<u8>)> {
    let mut upload = recorder.upload.lock();
    let (future, max_bytes) = upload.reads.pop_front()?;
    let remaining = upload.remaining.get_or_insert_with(Default::default);
    let length = max_bytes.min(remaining.len());
    Some((future, remaining.drain(..length).collect()))
}

/// A generous budget: these tests prove behaviour, not limits.
pub fn budget() -> RemainingBudget {
    RemainingBudget {
        occupancy_ms: 30_000,
        slice_wall_ms_cap: 60_000,
        spent_ns: 0,
    }
}

/// An HTTP dispatch a probe answers, built from the parts a test varies.
pub struct Request {
    method: &'static str,
    path: String,
    query: Vec<(String, String)>,
    body: Vec<u8>,
    now_ms: u64,
}

impl Request {
    pub fn get(path: &str) -> Self {
        Self::new("GET", path)
    }

    pub fn post(path: &str) -> Self {
        Self::new("POST", path)
    }

    fn new(method: &'static str, path: &str) -> Self {
        Self {
            method,
            path: path.to_string(),
            query: Vec::new(),
            body: Vec::new(),
            now_ms: 1,
        }
    }

    pub fn query(mut self, key: &str, value: impl ToString) -> Self {
        self.query.push((key.to_string(), value.to_string()));
        self
    }

    pub fn body(mut self, body: &[u8]) -> Self {
        self.body = body.to_vec();
        self
    }

    pub fn now_ms(mut self, now_ms: u64) -> Self {
        self.now_ms = now_ms;
        self
    }

    pub fn record(&self) -> GuestDispatch {
        GuestDispatch {
            dispatch_id: DispatchId::from_number(1),
            kind: DispatchKind::Http(HttpRequest {
                method: self.method.into(),
                url: format!("https://probe.test{}", self.path),
                path: self.path.clone(),
                query: self.query.clone(),
                headers: vec![],
            }),
            cancel_future: isoplane_contracts::identity::OperationId::NONE,
            occupancy_budget_ms: budget().occupancy_ms,
            pending_futures_limit: 64,
            now_ms: self.now_ms,
        }
    }

    /// Dispatches and returns the outcome, whatever it was.
    pub fn dispatch(&self, instance: &mut PrivateStore) -> SliceReport {
        instance.dispatch(&self.record(), budget())
    }

    /// Dispatches a request the probe must answer with 200 without waiting on
    /// a host operation other than reads of its upload, running the slices it
    /// asks for, and returns the body it wrote. A probe asks for a slice when
    /// it yields.
    pub fn answer(&self, instance: &mut PrivateStore, recorder: &Recorder) -> Vec<u8> {
        let record = self.record();
        *recorder.upload.lock() = super::bindings::Upload {
            remaining: (!self.body.is_empty()).then(|| self.body.iter().copied().collect()),
            reads: Default::default(),
        };
        let mut outcome = instance.dispatch(&record, budget());
        // Only a wake that delivers upload bytes is free: the body bounds those, and nothing
        // bounds a probe that keeps reading at the end of the upload or keeps yielding.
        let mut wakes_without_upload_bytes = 0;
        while outcome.completion == Completion::Parked && wakes_without_upload_bytes < 8 {
            if let Some((future, chunk)) = next_upload_read(recorder) {
                if chunk.is_empty() {
                    wakes_without_upload_bytes += 1;
                }
                outcome = instance.wake(
                    record.dispatch_id,
                    future,
                    &isoplane_contracts::guest::result::ResultRecord::Ok(chunk),
                    budget(),
                );
                continue;
            }
            wakes_without_upload_bytes += 1;
            let requested = {
                let mut slices = recorder.ready_slices.lock();
                slices
                    .iter()
                    .position(|(dispatch, _)| *dispatch == record.dispatch_id.number())
                    .and_then(|index| slices.remove(index))
            };
            let Some((dispatch, future)) = requested else {
                break;
            };
            outcome = instance.wake(
                DispatchId::from_number(dispatch),
                future,
                &isoplane_contracts::guest::result::ResultRecord::Ok(Vec::new()),
                budget(),
            );
        }
        assert_eq!(
            outcome.completion,
            Completion::Done,
            "the probe must finish {} without waiting on the host: {outcome:?}; imports: {:?}",
            self.path,
            recorder.calls.lock()
        );
        let response = recorder
            .responses
            .lock()
            .pop()
            .unwrap_or_else(|| panic!("the probe must respond to {}", self.path));
        assert_eq!(
            response.status, 200,
            "the probe must report success for {}",
            self.path
        );
        response.body
    }
}
