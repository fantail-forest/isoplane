mod compiled_guest;
pub mod fakes;
pub mod logging;
pub mod preparation;
use logging::GuestLogs;

pub use compiled_guest::engine_configuration;
use compiled_guest::engine_serving;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::guest::invocation::{DispatchKind, DispatchRecord, HttpRequest};
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_sandbox::wasm_sandbox::PreparedTemplate;
use isoplane_sandbox::wasm_sandbox::{
    testing::{MappedState, StoreBackend},
    CapturedState, Completion, GuestFileSystem, RemainingBudget, SliceReport, TemplateImage,
    WasmSandbox,
};

use isoplane_contracts::identity::{InstanceId, Revision};
use isoplane_execution::execution_engine::testing::ApplicationUsage;
use isoplane_execution::execution_engine::testing::{PendingOperations, Ready};
use isoplane_sandbox::wasm_sandbox::testing::Response;
use isoplane_sandbox::wasm_sandbox::OutboundConnections;
use {
    isoplane_execution::execution_engine::{
        testing::{InstanceExecution, LivePlatform, OperationRuntime, ReadySignal},
        ExecutionServices,
    },
    isoplane_sandbox::wasm_sandbox::testing::ApplicationPolicy,
};

/// How long a test waits on the reactor, a peer or a resolver before it is a hung test.
pub const WAKE_DEADLINE: Duration = Duration::from_secs(60);

/// Controlled network dependencies with production budgets, which tests cannot override.
///
/// ```compile_fail
/// let limits = isoplane_harness::production_connection_limits();
/// let policy = isoplane_sandbox::wasm_sandbox::OutboundConnections::system(limits).unwrap();
/// let network = isoplane_harness::Network(policy);
/// ```
pub struct Network(OutboundConnections);

/// The node's default outbound connection limits, which [`Network`] enforces.
pub fn production_connection_limits() -> isoplane_sandbox::wasm_sandbox::ConnectionLimits {
    let limits = isoplane_sandbox::wasm_sandbox::NetworkLimits::default();
    isoplane_sandbox::wasm_sandbox::ConnectionLimits::new(
        isoplane_sandbox::wasm_sandbox::ConnectionCeilings {
            in_progress: limits.instance_pending_connections,
            open: limits.instance_open_connections,
        },
    )
    .expect("the production connection limits must be valid")
}

/// The same value for both connection limits, so that attempts never wait
/// before the open limit refuses them.
pub fn uniform_connection_limits(
    connections: u64,
) -> isoplane_sandbox::wasm_sandbox::ConnectionLimits {
    isoplane_sandbox::wasm_sandbox::ConnectionLimits::new(
        isoplane_sandbox::wasm_sandbox::ConnectionCeilings {
            in_progress: connections,
            open: connections,
        },
    )
    .expect("test connection limits must be valid")
}

impl Default for Network {
    fn default() -> Self {
        Self(
            OutboundConnections::system(production_connection_limits())
                .expect("the production egress policy must initialize"),
        )
    }
}

impl Network {
    /// Uses a controlled resolver while retaining the production network budgets.
    pub fn with_resolver(resolver: Box<dyn isoplane_sandbox::wasm_sandbox::Resolver>) -> Self {
        Self(OutboundConnections::new(
            resolver,
            production_connection_limits(),
        ))
    }

    /// Restricts destinations to test peers or exercises a destination-policy refusal.
    pub fn with_destinations(
        mut self,
        destinations: Arc<dyn isoplane_sandbox::wasm_sandbox::DestinationPolicy>,
    ) -> Self {
        self.0 = self.0.with_destinations(destinations);
        self
    }

    /// Controls connection completion or transport buffering for networking tests.
    pub fn with_connections(
        mut self,
        connections: Arc<dyn isoplane_sandbox::wasm_sandbox::ConnectionFactory>,
    ) -> Self {
        self.0 = self.0.with_connections(connections);
        self
    }
}

struct Wake(tokio::sync::Notify);

impl ReadySignal for Wake {
    fn wake(
        &self,
        _: isoplane_execution::execution_engine::testing::ReadyWork,
    ) -> isoplane_execution::execution_engine::testing::ScheduleResult {
        self.0.notify_one();
        isoplane_execution::execution_engine::testing::ScheduleResult::Queued
    }
}

/// One instance's host resources with production limits and a real reactor.
pub struct Reactor {
    policy: ApplicationPolicy,
    /// The instance's host context: resources and responses.
    pub context: Arc<InstanceExecution>,
    /// The future table the reactor completes host work into.
    pub futures: Arc<PendingOperations>,
    wake: Arc<Wake>,
    platform_files: GuestFileSystem,
}

impl Reactor {
    /// A reactor using the production host's default outbound policy and limits.
    pub fn new(owner: InstanceId) -> Self {
        Self::with_network(owner, Network::default())
    }

    /// A reactor on the current tokio runtime for `owner`, whose outbound
    /// connections, lookups and fetches go through `network` and the real
    /// transport. The guest's PAL filesystem holds no files, including no
    /// default trust bundle; TLS tests supply their trust explicitly.
    pub fn with_network(owner: InstanceId, network: Network) -> Self {
        Self::with_platform_files(owner, network, GuestFileSystem::default())
    }

    /// As [`Self::with_network`], with `files` served read-only through the guest's
    /// PAL filesystem.
    pub fn with_platform_files(
        owner: InstanceId,
        network: Network,
        files: GuestFileSystem,
    ) -> Self {
        Self::configured(owner, network, files, |_| {})
    }

    /// Select application policy before opening the runtime. Each sibling
    /// gets its own resources under the same fixed limits.
    pub fn with_application(
        owner: InstanceId,
        network: Network,
        configure: impl FnOnce(&mut ApplicationPolicy),
    ) -> Self {
        Self::configured(owner, network, GuestFileSystem::default(), configure)
    }

    fn configured(
        owner: InstanceId,
        network: Network,
        files: GuestFileSystem,
        configure: impl FnOnce(&mut ApplicationPolicy),
    ) -> Self {
        let mut policy = ApplicationPolicy {
            module: Revision::new("returned-guest", "v1"),
            tenant: "returned-guest-test".into(),
            limits: isoplane_contracts::config::Limits {
                instance_memory_max: isoplane_contracts::config::DEFAULT_MEMORY_LIMIT_BYTES,
                ..Default::default()
            },
            allowlist: None,
        };
        configure(&mut policy);
        logging::LogCapture::global();
        let egress = Arc::new(network.0);
        let futures = Arc::new(PendingOperations::new(
            isoplane_execution::execution_engine::ExecutionConfig::default().buffered_future_bytes,
        ));
        let wake = Arc::new(Wake(tokio::sync::Notify::new()));
        let runtime = OperationRuntime::for_test(
            Arc::new(ExecutionServices::new(egress)),
            futures.clone(),
            wake.clone(),
        );
        Self {
            context: context(owner, policy.clone(), runtime),
            policy,
            futures,
            wake,
            platform_files: files,
        }
    }

    /// Another instance of the same application on this reactor's runtime,
    /// sharing its outbound policy, limits and future table, as instances of
    /// one execution engine do.
    pub fn sibling(&self, owner: InstanceId) -> Self {
        let runtime = self.context.test_runtime().clone();
        Self {
            context: context(owner, self.policy.clone(), runtime),
            policy: self.policy.clone(),
            futures: self.futures.clone(),
            wake: self.wake.clone(),
            platform_files: self.platform_files.clone(),
        }
    }

    /// The runtime this reactor's context carries.
    pub fn runtime(&self) -> &OperationRuntime {
        self.context.test_runtime()
    }

    /// The body of the `index`th response the guest created (1-based).
    pub fn response_body(&self, index: u32) -> Vec<u8> {
        self.context
            .test_platform()
            .inspect_responses()
            .get(index)
            .unwrap_or_else(|| panic!("the guest must have created response {index}"))
            .body()
    }

    /// The body of the `index`th response as text.
    pub fn response_text(&self, index: u32) -> String {
        String::from_utf8_lossy(&self.response_body(index)).into_owned()
    }
}

fn context(
    owner: InstanceId,
    policy: ApplicationPolicy,
    runtime: Arc<OperationRuntime>,
) -> Arc<InstanceExecution> {
    Arc::new(InstanceExecution::new(
        owner,
        policy,
        Arc::new(ApplicationUsage::new()),
        Some(runtime),
    ))
}

/// How a finishing loop wakes a parked guest.
#[derive(Clone, Copy)]
enum WakePath {
    /// Restore saved in-memory state and resume.
    Direct,
    /// Save and restore a local snapshot before resuming.
    ThroughDelta,
}

/// What a guest's template is loaded from on each engine that serves it.
#[derive(Clone)]
enum Source {
    Module {
        bytes: Arc<[u8]>,
        application_files: GuestFileSystem,
    },
    /// The shared runtime as Task compiled it, serving an application's files.
    SharedRuntime {
        application_files: GuestFileSystem,
    },
    Prepared(Arc<PreparedTemplate>),
    Application(preparation::shared_runtime::Application),
}

impl Source {
    fn serve(&self, files: GuestFileSystem) -> (WasmSandbox, TemplateImage) {
        match self {
            Source::Module {
                bytes,
                application_files,
            } => {
                let (engine, template) = engine_serving(bytes, files);
                let template = template
                    .with_application_files(application_files.clone())
                    .expect("bind application files to the returned guest");
                (engine, template)
            }
            Source::SharedRuntime { application_files } => {
                let engine = WasmSandbox::new(engine_configuration(files))
                    .expect("the returned-guest engine must initialize");
                let template = isoplane_fixtures::load_compiled_runtime(&engine)
                    .with_application_files(application_files.clone())
                    .expect("bind application files to the returned guest");
                (engine, template)
            }
            Source::Prepared(prepared) => {
                let engine = WasmSandbox::new(engine_configuration(files))
                    .expect("the returned-guest engine must initialize");
                let template = engine
                    .load_prepared_product_in(prepared, &std::env::temp_dir())
                    .unwrap_or_else(|error| panic!("the prepared template must load: {error:#}"));
                (engine, template)
            }
            Source::Application(application) => {
                let engine = WasmSandbox::new(engine_configuration(files))
                    .expect("the returned-guest engine must initialize");
                let template = application.load(&engine);
                (engine, template)
            }
        }
    }
}

/// A guest that returns to the host on an empty stack: parked or done, its
/// Store is destroyed, and the next call restores it on another thread.
pub struct ReturnedGuest {
    engine: WasmSandbox,
    template: TemplateImage,
    source: Source,
    platform_files: GuestFileSystem,
    context: Arc<InstanceExecution>,
    snapshot: Option<(CapturedState, Vec<u8>)>,
    dispatch_budget: RemainingBudget,
}

impl ReturnedGuest {
    /// Loads `module` for `reactor`'s instance.
    pub fn new(module: &[u8], reactor: &Reactor) -> Self {
        Self::with_application_files(module, Default::default(), reactor)
    }

    /// Loads a runtime or prepared module with its immutable application package.
    pub fn with_application_files(
        module: &[u8],
        application_files: GuestFileSystem,
        reactor: &Reactor,
    ) -> Self {
        Self::serving(
            Source::Module {
                bytes: module.into(),
                application_files,
            },
            reactor,
        )
    }

    /// Loads a managed behavior probe on the shared runtime for `reactor`.
    pub fn managed_probe(
        name: &str,
        runtime: isoplane_fixtures::GuestRuntime,
        reactor: &Reactor,
    ) -> Self {
        let isoplane_fixtures::GuestRuntime::Mono = runtime;
        let application_files = isoplane_fixtures::managed_probe(name)
            .into_iter()
            .map(|file| isoplane_sandbox::wasm_sandbox::GuestFile {
                path: file.path,
                bytes: file.bytes.into(),
                modified_ns: 0,
            })
            .collect();
        Self::serving(
            Source::SharedRuntime {
                application_files: GuestFileSystem::new(application_files)
                    .expect("valid managed probe package"),
            },
            reactor,
        )
    }

    /// Serves trusted preparation output for `reactor`'s instance, using
    /// the same sandbox configuration. Preparation must have used
    /// [`engine_configuration`] with the reactor's platform files.
    pub fn prepared(prepared: PreparedTemplate, reactor: &Reactor) -> Self {
        Self::serving(Source::Prepared(Arc::new(prepared)), reactor)
    }

    /// Serves an application prepared on the shared runtime for `reactor`'s
    /// instance, as a node loads its layer over the runtime's baseline. The
    /// preparation must have used [`engine_configuration`].
    pub fn application(
        application: &preparation::shared_runtime::Application,
        reactor: &Reactor,
    ) -> Self {
        Self::serving(Source::Application(application.clone()), reactor)
    }

    fn serving(source: Source, reactor: &Reactor) -> Self {
        let (engine, template) = source.serve(reactor.platform_files.clone());
        Self {
            engine,
            template,
            source,
            platform_files: reactor.platform_files.clone(),
            context: reactor.context.clone(),
            snapshot: None,
            dispatch_budget: budget(&reactor.context),
        }
    }

    /// Serves `files` to the guest from its next activation on: the engine
    /// is rebuilt around the new set (a node's set is fixed for its life, so
    /// this is a new node process serving the guest's saved state) and the
    /// guest's saved memory carries over unchanged.
    pub fn serve_platform_files(&mut self, files: GuestFileSystem) {
        let (engine, template) = self.source.serve(files.clone());
        self.engine = engine;
        self.template = template;
        self.platform_files = files;
    }

    /// A second guest on the same engine whose first activation restores
    /// this guest's saved memory: what activating a template that already
    /// holds the guest's cached state amounts to. This guest keeps its own
    /// copy.
    pub fn activated_from_image(&self, reactor: &Reactor) -> Self {
        let (engine, template) = self.source.serve(self.platform_files.clone());
        Self {
            engine,
            template,
            source: self.source.clone(),
            platform_files: self.platform_files.clone(),
            context: reactor.context.clone(),
            snapshot: self.snapshot.clone(),
            dispatch_budget: budget(&reactor.context),
        }
    }

    /// Dispatches `GET path` on a fresh Store restored from the last return.
    pub fn start(&mut self, path: &str) -> SliceReport {
        self.start_request(request("GET", path, vec![]))
    }

    /// Dispatches `request` on a fresh Store restored from the last return.
    pub fn start_request(&mut self, request: HttpRequest) -> SliceReport {
        let dispatch_id = self.context.dispatch_id().max(1);
        let now_ms = self.context.slice_clock_ms();
        self.context.begin_bodyless_http_slice(now_ms, dispatch_id);
        self.dispatch_budget = budget(&self.context);
        let mut instance = self.activate();
        let outcome = instance.dispatch(
            &DispatchRecord {
                dispatch_id,
                kind: DispatchKind::Http(request),
                cancel_future: 0,
                occupancy_budget_ms: self
                    .context
                    .test_platform()
                    .limits()
                    .occupancy_ms_per_dispatch,
                pending_futures_limit: self
                    .context
                    .test_platform()
                    .limits()
                    .pending_futures_per_dispatch,
                now_ms,
            },
            self.dispatch_budget,
        );
        let snapshot = capture(&mut instance, &outcome);
        self.record_return(&outcome, snapshot);
        outcome
    }

    async fn await_completion(&self, reactor: &Reactor) -> Ready {
        tokio::time::timeout(
            WAKE_DEADLINE,
            next_completion(&reactor.futures, self.context.instance(), &reactor.wake.0),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the reactor must deliver a completion before the test deadline; logs: {:?}",
                self.context.logs()
            )
        })
    }

    /// Waits for the reactor to signal readiness, then delivers the ready
    /// completion to the guest restored on another thread.
    pub async fn wake(&mut self, reactor: &Reactor) -> SliceReport {
        let ready = self.await_completion(reactor).await;
        self.restore_and_wake(ready.future, &ready.result)
    }

    /// Polls the saved guest without delivering a host completion.
    pub fn poll(&mut self) -> SliceReport {
        self.restore_and_wake(0, &ResultRecord::Ok(Vec::new()))
    }

    /// Saves the parked guest in a local snapshot reservation and restores it
    /// on another worker before waking. Host resources stay in the same context.
    pub async fn wake_through_delta(&mut self, reactor: &Reactor) -> SliceReport {
        let ready = self.await_completion(reactor).await;
        self.restore_delta_and_wake(ready.future, &ready.result)
            .await
    }

    /// Restores the parked guest from a local snapshot and polls its ready
    /// managed work without delivering a host result. Held I/O stays held.
    pub async fn poll_through_delta(&mut self) -> SliceReport {
        self.restore_delta_and_wake(0, &ResultRecord::Ok(Vec::new()))
            .await
    }

    async fn restore_delta_and_wake(&mut self, future: u64, result: &ResultRecord) -> SliceReport {
        let (image, memory) = self
            .snapshot
            .take()
            .expect("a wake must follow an empty-stack park");
        use isoplane_sandbox::wasm_sandbox::checkpoint::backing::SnapshotStorage;
        let storage =
            isoplane_sandbox::wasm_sandbox::checkpoint::backing::LocalSnapshotStorage::new(
                std::env::temp_dir(),
            )
            .expect("local snapshot storage");
        let bytes = isoplane_sandbox::wasm_sandbox::checkpoint::codec::size_bound(
            isoplane_sandbox::wasm_sandbox::checkpoint::codec::SnapshotShape {
                max_memory_bytes: memory.len() as u64,
                mutable_globals: image.globals.len(),
            },
        )
        .expect("bound the parked guest snapshot");
        let mut reservation = storage
            .reserve(isoplane_sandbox::wasm_sandbox::checkpoint::backing::SnapshotBytes(bytes))
            .expect("reserve backing for the parked guest");
        let binding = isoplane_sandbox::wasm_sandbox::checkpoint::Binding::new(
            self.template.identity(),
            isoplane_contracts::guest::ABI_REV,
        );
        isoplane_sandbox::wasm_sandbox::checkpoint::codec::save(
            reservation.as_mut(),
            binding,
            image,
            &memory,
            &self.template.memory_image_arc(),
            None,
        )
        .expect("capture the parked guest into its local reservation");
        let saved = isoplane_sandbox::wasm_sandbox::checkpoint::codec::Snapshot::open(
            reservation.as_mut(),
            binding,
        )
        .expect("validate the local snapshot binding and header");
        let (outcome, snapshot) = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut instance = self
                        .engine
                        .open_fixture(&self.template, LivePlatform::boxed(self.context.clone()))
                        .expect("the guest must activate on another worker");
                    instance
                        .restore_mutable_state(saved.image())
                        .expect("restore parked mutable state");
                    saved
                        .apply(reservation.as_mut(), instance.memory())
                        .expect("restore parked memory over the template");
                    let outcome = instance.wake(
                        self.context.dispatch_id(),
                        future,
                        result,
                        self.dispatch_budget,
                    );
                    let snapshot = capture(&mut instance, &outcome);
                    (outcome, snapshot)
                })
                .join()
                .expect("the worker must not panic")
        });
        self.record_return(&outcome, snapshot);
        outcome
    }

    /// Starts `path` and wakes the guest until it finishes, failing after
    /// `max_wakes` wakes so a guest that never finishes is a failed test
    /// rather than a hung one.
    pub async fn run(&mut self, reactor: &Reactor, path: &str, max_wakes: usize) -> SliceReport {
        let mut outcome = self.start(path);
        let mut wakes = 0;
        while outcome.completion == Completion::Parked {
            assert!(
                wakes < max_wakes,
                "{path} must finish within {max_wakes} wakes; logs: {:?}",
                self.context.logs()
            );
            outcome = self.wake(reactor).await;
            wakes += 1;
        }
        outcome
    }

    /// Runs `path` to completion and returns the text it answered with,
    /// failing on any outcome but a completed dispatch.
    pub async fn answer(&mut self, reactor: &Reactor, path: &str, max_wakes: usize) -> String {
        let outcome = self.run(reactor, path, max_wakes).await;
        self.text_of(path, outcome)
    }

    /// Wakes a started, parked dispatch until it finishes and returns the
    /// text it answered with, failing after `max_wakes` wakes.
    pub async fn finish(&mut self, reactor: &Reactor, max_wakes: usize) -> String {
        self.finish_counting(reactor, max_wakes).await.0
    }

    /// As [`Self::finish`], also returning how many wakes it took.
    pub async fn finish_counting(
        &mut self,
        reactor: &Reactor,
        max_wakes: usize,
    ) -> (String, usize) {
        self.finish_with(reactor, max_wakes, WakePath::Direct).await
    }

    /// As [`Self::finish`], saving and restoring a local snapshot before each wake.
    pub async fn finish_through_deltas(&mut self, reactor: &Reactor, max_wakes: usize) -> String {
        self.finish_with(reactor, max_wakes, WakePath::ThroughDelta)
            .await
            .0
    }

    async fn finish_with(
        &mut self,
        reactor: &Reactor,
        max_wakes: usize,
        wake: WakePath,
    ) -> (String, usize) {
        let mut wakes = 0;
        let mut outcome = self.wake_as(reactor, wake).await;
        wakes += 1;
        while outcome.completion == Completion::Parked {
            assert!(
                wakes < max_wakes,
                "the dispatch must finish within {max_wakes} wakes; logs: {:?}",
                self.context.logs()
            );
            outcome = self.wake_as(reactor, wake).await;
            wakes += 1;
        }
        (self.text_of("the dispatch", outcome), wakes)
    }

    async fn wake_as(&mut self, reactor: &Reactor, wake: WakePath) -> SliceReport {
        match wake {
            WakePath::Direct => self.wake(reactor).await,
            WakePath::ThroughDelta => self.wake_through_delta(reactor).await,
        }
    }

    /// The text a completed dispatch answered with, failing on any other
    /// outcome; for a test that drives the wakes itself.
    pub fn text_of_outcome(&self, outcome: SliceReport) -> String {
        self.text_of("the dispatch", outcome)
    }

    /// The response a completed dispatch answered with, status and headers
    /// included, failing on any other outcome; for a test that drives the
    /// wakes itself.
    pub fn response_of_outcome(&self, outcome: SliceReport) -> Response {
        self.response_of("the dispatch", outcome)
    }

    fn text_of(&self, what: &str, outcome: SliceReport) -> String {
        String::from_utf8_lossy(&self.response_of(what, outcome).body()).into_owned()
    }

    fn response_of(&self, what: &str, outcome: SliceReport) -> Response {
        let isoplane_contracts::guest::status::PollStatus::Done { response } = outcome.status
        else {
            panic!(
                "{what} must complete: {outcome:?}; logs: {:?}",
                self.context.logs()
            );
        };
        self.context
            .test_platform()
            .inspect_responses()
            .take(response)
            .unwrap_or_else(|| panic!("{what} must produce a response"))
    }

    fn record_return(&mut self, outcome: &SliceReport, snapshot: Option<(CapturedState, Vec<u8>)>) {
        self.dispatch_budget = self.dispatch_budget.after(
            self.dispatch_budget
                .spent_ns
                .saturating_add(outcome.occupancy_ns),
        );
        self.snapshot = snapshot;
    }

    fn activate(&mut self) -> MappedState {
        let mut instance = self
            .engine
            .open_fixture(&self.template, LivePlatform::boxed(self.context.clone()))
            .expect("the guest must activate");
        if let Some((image, memory)) = self.snapshot.take() {
            instance
                .restore_mutable_state(&image)
                .expect("the returning guest must restore its saved state");
            instance.memory().copy_from_slice(&memory);
        }
        instance
    }

    fn restore_and_wake(&mut self, future: u64, result: &ResultRecord) -> SliceReport {
        let (image, memory) = self
            .snapshot
            .take()
            .expect("a wake must follow an empty-stack park");
        let (outcome, snapshot) = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut instance = self
                        .engine
                        .open_fixture(&self.template, LivePlatform::boxed(self.context.clone()))
                        .expect("the guest must activate on another worker");
                    instance
                        .restore_mutable_state(&image)
                        .expect("the guest globals must restore");
                    instance.memory().copy_from_slice(&memory);
                    let outcome = instance.wake(
                        self.context.dispatch_id(),
                        future,
                        result,
                        self.dispatch_budget,
                    );
                    let snapshot = capture(&mut instance, &outcome);
                    (outcome, snapshot)
                })
                .join()
                .expect("the worker must not panic")
        });
        self.record_return(&outcome, snapshot);
        outcome
    }
}

/// A bodiless `method path` request to the guest's host, with `headers`.
pub fn request(method: &str, path: &str, headers: Vec<(String, String)>) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        url: format!("https://guest.test{path}"),
        path: path.into(),
        query: vec![],
        headers,
    }
}

fn capture(instance: &mut MappedState, outcome: &SliceReport) -> Option<(CapturedState, Vec<u8>)> {
    matches!(outcome.completion, Completion::Parked | Completion::Done).then(|| {
        (
            instance
                .capture_mutable_state()
                .expect("an empty-stack return must be capturable"),
            instance.memory().to_vec(),
        )
    })
}

fn budget(context: &InstanceExecution) -> RemainingBudget {
    RemainingBudget {
        occupancy_ms: context.test_platform().limits().occupancy_ms_per_dispatch,
        slice_wall_ms_cap: isoplane_execution::execution_engine::ExecutionConfig::default()
            .slice_wall_ms_cap,
        spent_ns: 0,
    }
}

async fn next_completion(
    futures: &PendingOperations,
    owner: InstanceId,
    wake: &tokio::sync::Notify,
) -> Ready {
    loop {
        if let Some(ready) = futures.take_ready(owner) {
            return ready;
        }
        // Notifications coalesce and can outlive a cancelled completion.
        // The table, not a wake permit, determines whether work is ready.
        wake.notified().await;
    }
}

#[cfg(test)]
mod occupancy_tests;

#[cfg(test)]
mod completion_tests {
    use super::*;

    use isoplane_execution::execution_engine::testing::WakeTarget;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[tokio::test]
    async fn the_harness_enforces_the_live_buffer_limit() {
        let owner = InstanceId(1);
        let reactor = Reactor::new(owner);
        let limit =
            isoplane_execution::execution_engine::ExecutionConfig::default().buffered_future_bytes;
        let retained = alloc(&reactor.futures, owner);
        let shed = alloc(&reactor.futures, owner);
        reactor
            .futures
            .complete(retained, ResultRecord::Ok(vec![0; limit]));
        reactor.futures.complete(shed, ResultRecord::Ok(vec![1]));
        assert_eq!(
            reactor
                .futures
                .take_ready(owner)
                .map(|ready| (ready.future, ready.result))
                .expect("retained result"),
            (retained, ResultRecord::Ok(vec![0; limit]))
        );
        assert_eq!(
            reactor
                .futures
                .take_ready(owner)
                .map(|ready| (ready.future, ready.result))
                .expect("rejected result"),
            (
                shed,
                ResultRecord::Err(isoplane_contracts::guest::result::FutureError::BufferLimit)
            )
        );
    }

    fn complete(table: &PendingOperations, owner: InstanceId, id: u64) {
        assert_eq!(
            table.complete(id, ResultRecord::Ok(vec![7])),
            WakeTarget::Instance(owner),
            "the completion must belong to the waiting guest"
        );
    }

    fn alloc(table: &PendingOperations, owner: InstanceId) -> u64 {
        table
            .alloc(
                owner,
                1,
                "sleep",
                isoplane_contracts::config::Limits::default().pending_futures_per_dispatch,
            )
            .expect("the test dispatch must have a free future slot")
    }

    #[test]
    fn coalesced_notifications_do_not_hide_a_second_ready_completion() {
        let table = PendingOperations::new(
            isoplane_execution::execution_engine::ExecutionConfig::default().buffered_future_bytes,
        );
        let owner = InstanceId(1);
        let wake = tokio::sync::Notify::new();
        let first = alloc(&table, owner);
        let second = alloc(&table, owner);
        complete(&table, owner, first);
        complete(&table, owner, second);
        wake.notify_one();
        let mut context = Context::from_waker(Waker::noop());
        for id in [first, second] {
            let mut waiter = std::pin::pin!(next_completion(&table, owner, &wake));
            assert_eq!(
                waiter
                    .as_mut()
                    .poll(&mut context)
                    .map(|ready| (ready.future, ready.result)),
                Poll::Ready((id, ResultRecord::Ok(vec![7]))),
                "each ready completion must be delivered even when wake permits coalesce"
            );
        }
    }

    #[test]
    fn a_cancelled_completion_notification_does_not_disrupt_the_next_completion() {
        let table = PendingOperations::new(
            isoplane_execution::execution_engine::ExecutionConfig::default().buffered_future_bytes,
        );
        let owner = InstanceId(1);
        let wake = tokio::sync::Notify::new();
        let cancelled = alloc(&table, owner);
        complete(&table, owner, cancelled);
        wake.notify_one();
        assert!(
            table.cancel_owned(owner, cancelled.into()),
            "the old completion must be cancelled"
        );
        let pending = alloc(&table, owner);
        let mut waiter = std::pin::pin!(next_completion(&table, owner, &wake));
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(
            waiter
                .as_mut()
                .poll(&mut context)
                .map(|ready| (ready.future, ready.result)),
            Poll::Pending,
            "a stale notification must wait for a real completion"
        );
        complete(&table, owner, pending);
        wake.notify_one();
        assert_eq!(
            waiter
                .as_mut()
                .poll(&mut context)
                .map(|ready| (ready.future, ready.result)),
            Poll::Ready((pending, ResultRecord::Ok(vec![7]))),
            "the replacement completion must still wake its guest"
        );
    }
}
