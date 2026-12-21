use isoplane_harness::execution;
use isoplane_harness::logging::GuestLogs;
#[path = "common/managed.rs"]
mod managed;

use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::{
    testing::RequestRoute, ExecutionConfig, ExecutionEngine,
};
use isoplane_fixtures::GuestRuntime;
use isoplane_sandbox::wasm_sandbox::testing::ActivationImage;
use isoplane_sandbox::wasm_sandbox::WasmSandbox;
use std::sync::Arc;
use std::time::Duration;

/// The shared runtime Task compiled, loaded once for every test in this binary on an engine
/// with room for each test's instances.
fn shared_runtime() -> &'static (
    Arc<WasmSandbox>,
    isoplane_sandbox::wasm_sandbox::testing::TemplateImage,
) {
    static RUNTIME: std::sync::OnceLock<(
        Arc<WasmSandbox>,
        isoplane_sandbox::wasm_sandbox::testing::TemplateImage,
    )> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        let engine = Arc::new(
            WasmSandbox::new(isoplane_fixtures::engine_config(32))
                .expect("the managed fixture engine must start"),
        );
        let template = isoplane_fixtures::load_compiled_runtime(&engine);
        (engine, template)
    })
}

fn cleanup_executor(
    runtime: GuestRuntime,
    work: Arc<PendingWork>,
    operation: &str,
) -> (Arc<ExecutionEngine>, Revision) {
    cleanup_executor_with(
        isoplane_harness::fakes::execution_config("managed-cleanup"),
        runtime,
        work,
        operation,
    )
}

fn cleanup_executor_with(
    config: ExecutionConfig,
    runtime: GuestRuntime,
    work: Arc<PendingWork>,
    operation: &str,
) -> (Arc<ExecutionEngine>, Revision) {
    isoplane_harness::logging::LogCapture::global();
    let GuestRuntime::Mono = runtime;
    let (engine, template) = shared_runtime();
    let module = Revision::new("managed-cleanup", "v1");
    let template = template
        .clone()
        .with_application_files(managed::files("isoplane_guest_dotnet_native_io"))
        .expect("the cleanup fixture must bind its application files");
    let activator = ActivationImage::new(engine.clone(), template, module.clone());
    let executor = if operation == "/timer" {
        execution::start_resolving(config, "93.184.216.34:80").0
    } else {
        let egress = isoplane_sandbox::wasm_sandbox::ConnectionSettings::new(
            Box::new(PendingResolver(work.clone())),
            isoplane_harness::uniform_connection_limits(32),
        )
        .with_connections(Arc::new(PendingConnection(work)));
        let services = Arc::new(
            isoplane_sandbox::wasm_sandbox::OperationServices::with_http(
                egress,
                Arc::new(isoplane_harness::fakes::FakeFetcher::default()),
            ),
        );
        ExecutionEngine::new(config, services).expect("the production executor must start")
    };
    executor
        .register_module(
            "tenant",
            Arc::new(activator),
            execution::manifest("managed-cleanup"),
        )
        .expect("the cleanup module must register");
    (executor, module)
}

async fn dispatch_at_idle(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    path: &str,
) -> isoplane_execution::execution_engine::testing::InvocationReply {
    let result = dispatch_request(executor, module, path);
    wait_until_idle(executor, module).await;
    result
}

fn dispatch_request(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    operation: &str,
) -> isoplane_execution::execution_engine::testing::InvocationReply {
    let path = format!("/cleanup{operation}");
    let request = HttpRequest {
        method: "GET".into(),
        url: format!("https://cleanup.test{path}"),
        path: path.clone(),
        query: vec![],
        headers: vec![],
    };
    let result = executor
        .dispatch_blocking(
            module,
            RequestRoute::Handler { route: path },
            executor.http_record(module, request),
            Duration::from_secs(60),
        )
        .expect("the managed request must complete");
    assert_eq!(
        result.status, 200,
        "the fixture must complete normally: {result:?}"
    );
    result
}

async fn wait_until_idle(executor: &Arc<ExecutionEngine>, module: &Revision) {
    // The response precedes release into the warm pool. Observe that boundary
    // before inspecting cleanup or dispatching onto the same instance again.
    tokio::time::timeout(Duration::from_secs(60), async {
        while executor.idle_instances(module) != Some(1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the completed guest must return to the warm pool");
}

async fn check_work_after_the_response(runtime: GuestRuntime, operation: &str) {
    let work = Arc::new(PendingWork::default());
    let (executor, module) = cleanup_executor(runtime, work.clone(), operation);
    let armed = dispatch_request(&executor, &module, operation);
    assert_eq!(
        armed.body.as_ref(),
        b"armed",
        "the client is answered while the guest's operation is still pending"
    );
    wait_until_idle(&executor, &module).await;
    // Returning the store precedes terminal accounting. Require both
    // milestones while the operation is still held by this test.
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.counters().measured_dispatches() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the request's measurement must not wait for the retained operation");
    assert_eq!(
        executor.counters().measured_dispatches(),
        1,
        "request completion does not wait for the pending operation"
    );
    work.release.notify_one();
    let callback = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(record) = executor
                .slot(armed.instance)
                .expect("retained instance")
                .test_context()
                .logs()
                .into_iter()
                .find(|record| record.fields.contains("retained-operation-completed"))
            {
                break record;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background work must finish without a later request");
    assert_eq!(
        callback.dispatch,
        isoplane_execution::execution_engine::testing::INSTANCE_WORK
    );
    wait_until_idle(&executor, &module).await;
    let observed = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_eq!(
        observed.instance, armed.instance,
        "work left after the response must not cost its instance"
    );
    assert_eq!(
        observed.body.as_ref(),
        b"2:1",
        "the left-behind work must have run to completion on the instance"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "the finished work must leave no host futures behind"
    );
    executor.shutdown_blocking();
}

#[derive(Default)]
struct PendingWork {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    clock_barrier: tokio::sync::Notify,
    release_clock: tokio::sync::Notify,
}

impl PendingWork {
    /// Holds the operation until the test releases it.
    async fn wait(self: &Arc<Self>) {
        self.started.notify_one();
        self.release.notified().await;
    }
}

struct PendingResolver(Arc<PendingWork>);
#[async_trait::async_trait]
impl isoplane_sandbox::wasm_sandbox::Resolver for PendingResolver {
    async fn resolve(
        &self,
        name: &str,
        port: u16,
    ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
        match name {
            "pending.test" => self.0.wait().await,
            "barrier.test" => self.0.started.notified().await,
            "clock-barrier.test" => {
                self.0.clock_barrier.notify_one();
                self.0.release_clock.notified().await;
            }
            other => panic!("unexpected fixture DNS request: {other}"),
        }
        Ok(vec![std::net::SocketAddr::from(([93, 184, 216, 34], port))])
    }
}

struct PendingConnection(Arc<PendingWork>);
#[async_trait::async_trait]
impl isoplane_sandbox::wasm_sandbox::ConnectionFactory for PendingConnection {
    async fn connect(
        &self,
        _owner: &isoplane_sandbox::wasm_sandbox::ConnectionOwner,
        destination: std::net::SocketAddr,
    ) -> std::io::Result<tokio::net::TcpStream> {
        assert_eq!(
            destination,
            std::net::SocketAddr::from(([93, 184, 216, 34], 80)),
            "the fixture must request its explicitly controlled peer"
        );
        self.0.wait().await;
        Err(std::io::ErrorKind::ConnectionRefused.into())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_cancelled_request_fails_without_discarding_its_instance() {
    let (executor, module) = cleanup_executor(
        GuestRuntime::Mono,
        Arc::new(PendingWork::default()),
        "/timer",
    );
    let before = dispatch_at_idle(&executor, &module, "/observe").await;
    let request = HttpRequest {
        method: "GET".into(),
        url: "https://cleanup.test/cleanup/cancel".into(),
        path: "/cleanup/cancel".into(),
        query: vec![],
        headers: vec![],
    };
    let cancelled = executor
        .dispatch(
            &module,
            RequestRoute::Handler {
                route: request.path.clone(),
            },
            executor.http_record(&module, request),
            Duration::from_secs(60),
        )
        .await
        .expect("the cancelled request must settle");
    assert_eq!(cancelled.status, 500);
    assert_eq!(
        cancelled.completion,
        isoplane_sandbox::wasm_sandbox::Completion::Failed
    );
    assert_eq!(cancelled.instance, before.instance);
    wait_until_idle(&executor, &module).await;
    let after = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_eq!(after.instance, before.instance);
    assert_eq!(
        after.body.as_ref(),
        b"3:1",
        "cancellation must run finally and preserve instance state"
    );
    assert_eq!(executor.metrics().cancellation_grace_kills, 0);
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_request_failures_leave_other_requests_and_instance_state_intact() {
    tokio::time::timeout(Duration::from_secs(60), async {
        for (path, status, completion) in [
            (
                "/cleanup/throw",
                500,
                isoplane_sandbox::wasm_sandbox::Completion::Failed,
            ),
            (
                "/cleanup/cancel",
                500,
                isoplane_sandbox::wasm_sandbox::Completion::Failed,
            ),
        ] {
            let work = Arc::new(PendingWork::default());
            let (executor, module) = cleanup_executor(GuestRuntime::Mono, work.clone(), "/dns");
            let request = |path: &str| HttpRequest {
                method: "GET".into(),
                url: format!("https://cleanup.test{path}"),
                path: path.into(),
                query: vec![],
                headers: vec![],
            };
            let waiting_executor = executor.clone();
            let waiting_module = module.clone();
            let waiting_request = request("/cleanup/wait");
            let waiting = tokio::spawn(async move {
                waiting_executor
                    .dispatch(
                        &waiting_module,
                        RequestRoute::Handler {
                            route: waiting_request.path.clone(),
                        },
                        waiting_executor.http_record(&waiting_module, waiting_request),
                        Duration::from_secs(60),
                    )
                    .await
                    .expect("the concurrent request must complete")
            });
            work.started.notified().await;
            let instances = executor.resident_ids();
            assert_eq!(instances.len(), 1);
            let failed_request = request(path);
            let failure = executor
                .dispatch(
                    &module,
                    RequestRoute::Handler { route: path.into() },
                    executor.http_record(&module, failed_request),
                    Duration::from_secs(60),
                )
                .await
                .expect("the failing handler must settle");
            assert_eq!(
                failure.instance, instances[0],
                "the requests must share their instance"
            );
            assert_eq!((failure.status, failure.completion), (status, completion));
            work.release.notify_one();
            let success = waiting
                .await
                .expect("the waiting request task must not panic");
            assert_eq!(success.instance, failure.instance);
            assert_eq!(success.status, 200);
            assert_eq!(success.body.as_ref(), b"released");
            wait_until_idle(&executor, &module).await;
            let next = dispatch_at_idle(&executor, &module, "/observe").await;
            assert_eq!(next.instance, failure.instance);
            assert_eq!(
                next.body.as_ref(),
                if path == "/cleanup/cancel" {
                    b"3:1"
                } else {
                    b"3:0"
                }
            );
            if status == 500 {
                use isoplane_contracts::dispatch::Invocation;
                use isoplane_contracts::dispatch::InvocationDispatcher;
                use isoplane_contracts::identity::CodeTier;
                let target = executor
                    .local_target(&module, CodeTier::Fast)
                    .unwrap()
                    .pin(Arc::new(()))
                    .unwrap();
                let permit = isoplane_contracts::dispatch::WorkPermit::hold(&target, Box::new(()));
                let mut response = InvocationDispatcher::dispatch(
                    executor.as_ref(),
                    target,
                    Invocation::http(
                        isoplane_contracts::identity::InvocationId::issue().unwrap(),
                        request(path).into(),
                        isoplane_contracts::streams::Upload {
                            possible: false,
                            reader: Box::new(EmptyUpload),
                        },
                        permit,
                    ),
                    Default::default(),
                    Default::default(),
                )
                .await
                .expect("dispatch admitted")
                .reply()
                .await
                .expect("reply stream")
                .expect("a handler failure must produce an HTTP response");
                assert_eq!(response.head.status, 500);
                assert_eq!(
                    response
                        .body
                        .read()
                        .await
                        .expect("a complete error response"),
                    None
                );
                wait_until_idle(&executor, &module).await;
                assert!(executor.slot(failure.instance).is_some());
            }
            executor.shutdown_blocking();
        }
    })
    .await
    .expect("request failures must not strand concurrent work");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fatal_exception_inside_an_aggregate_discards_the_instance() {
    let (executor, module) = cleanup_executor(
        GuestRuntime::Mono,
        Arc::new(PendingWork::default()),
        "/timer",
    );
    let before = dispatch_at_idle(&executor, &module, "/observe").await;
    wait_until_idle(&executor, &module).await;
    let request = HttpRequest {
        method: "GET".into(),
        url: "https://cleanup.test/cleanup/fatal-aggregate".into(),
        path: "/cleanup/fatal-aggregate".into(),
        query: vec![],
        headers: vec![],
    };
    let failed = executor
        .dispatch(
            &module,
            RequestRoute::Handler {
                route: request.path.clone(),
            },
            executor.http_record(&module, request),
            Duration::from_secs(60),
        )
        .await
        .expect("fatal response");
    assert_eq!(
        failed.completion,
        isoplane_sandbox::wasm_sandbox::Completion::Trapped
    );
    assert_eq!(failed.instance, before.instance);
    let next = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_ne!(next.instance, before.instance);
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_left_pending_keeps_its_instance() {
    let (executor, module) = cleanup_executor(
        GuestRuntime::Mono,
        Arc::new(PendingWork::default()),
        "/timer",
    );
    let long = dispatch_at_idle(&executor, &module, "/timer").await;
    assert_eq!(
        long.body.as_ref(),
        b"armed",
        "step 1: the guest must leave a timer pending"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor
            .futures()
            .pending_of_dispatch(
                long.instance,
                isoplane_execution::execution_engine::testing::INSTANCE_WORK,
                "poll_call",
            )
            .len()
            != 1
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the background timer driver must arm its retained timer");
    // Timer registration is visible before the background slice returns to the pool.
    wait_until_idle(&executor, &module).await;
    let waiting = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_eq!(
        (waiting.instance, waiting.body.as_ref()),
        (long.instance, &b"2:0"[..]),
        "step 2: the instance must be kept, its timer not yet due"
    );
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lookup_left_pending_after_the_response_completes_on_its_instance() {
    check_work_after_the_response(GuestRuntime::Mono, "/dns").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_resuming_on_its_dispatch_context_after_the_response_completes_on_its_instance() {
    check_work_after_the_response(GuestRuntime::Mono, "/dns-on-context").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_left_pending_after_the_response_completes_on_its_instance() {
    check_work_after_the_response(GuestRuntime::Mono, "/socket").await;
}

async fn check_guest_timer_after_clock_advances(runtime: GuestRuntime) {
    let work = Arc::new(PendingWork::default());
    let (executor, module) = cleanup_executor(runtime, work.clone(), "/dns");
    let armed = dispatch_at_idle(&executor, &module, "/observe").await;
    let slot = executor
        .slot(armed.instance)
        .expect("the reused handler must remain resident");
    let after_deadline_ms = slot.test_context().slice_clock_ms() + 2 * 24 * 60 * 60 * 1000;
    slot.test_context().begin_slice(
        after_deadline_ms,
        slot.test_context().dispatch_id().number(),
    );

    let requester = executor.clone();
    let request_module = module.clone();
    let response = tokio::task::spawn_blocking(move || {
        let request = HttpRequest {
            method: "GET".into(),
            url: "https://cleanup.test/cleanup/drive-timer".into(),
            path: "/cleanup/drive-timer".into(),
            query: vec![],
            headers: vec![],
        };
        requester.dispatch_blocking(
            &request_module,
            RequestRoute::Handler {
                route: "/cleanup/drive-timer".into(),
            },
            requester.http_record(&request_module, request),
            Duration::from_secs(10),
        )
    });
    tokio::time::timeout(Duration::from_secs(60), work.clock_barrier.notified())
        .await
        .expect("the later dispatch must register its timer before clock advancement");
    tokio::time::timeout(Duration::from_secs(60), async {
        while slot.state() != isoplane_contracts::config::LifecycleTier::Parked {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("clock advancement must occur after the guest returns to its parked boundary");
    slot.test_context().begin_slice(
        after_deadline_ms + 10,
        slot.test_context().dispatch_id().number(),
    );
    work.release_clock.notify_one();
    let result = response
        .await
        .expect("the dispatch thread must not panic")
        .expect("a later dispatch's own timer must complete after its deadline");
    assert_eq!(
        result.status, 200,
        "the dispatch's own timer must complete: {result:?}"
    );
    assert_eq!(result.body.as_ref(), b"2:0", "no other callback may run");
    wait_until_idle(&executor, &module).await;
    assert_eq!(
        executor.metrics().dispatches,
        2,
        "request timers and unsafe callbacks must complete without background dispatches"
    );
    let observed = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_eq!(
        observed.body.as_ref(),
        b"3:0",
        "a delayed continuation must not run after the second response was formed"
    );
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_interpreted_guest_drives_its_timer_after_clock_advances() {
    check_guest_timer_after_clock_advances(GuestRuntime::Mono).await;
}

async fn check_dormant_promise(runtime: GuestRuntime) {
    let (executor, module) = cleanup_executor(runtime, Arc::new(PendingWork::default()), "/timer");
    let armed = dispatch_at_idle(&executor, &module, "/promise-arm").await;
    assert_eq!(
        armed.body.as_ref(),
        b"armed",
        "the first dispatch must register a dormant managed continuation"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "a managed promise must remain invisible to native-future detection after response"
    );
    let signalled = dispatch_at_idle(&executor, &module, "/promise-signal").await;
    assert_eq!(
        signalled.instance, armed.instance,
        "the later dispatch must signal the retained promise in the same guest"
    );
    assert_eq!(
        signalled.body.as_ref(),
        b"signalled",
        "the later dispatch must complete the managed promise"
    );
    let callback = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(record) = executor
                .slot(armed.instance)
                .expect("retained instance")
                .test_context()
                .logs()
                .into_iter()
                .find(|record| record.fields.contains("retained-promise-completed"))
            {
                break record;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the retained continuation must run");
    assert_eq!(
        callback.dispatch,
        isoplane_execution::execution_engine::testing::INSTANCE_WORK,
        "the signalling request must not execute the retained callback"
    );
    let observed = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_eq!(
        observed.instance, armed.instance,
        "the callback observation must retain the original guest state"
    );
    assert_eq!(
        String::from_utf8_lossy(&observed.body),
        "3:1",
        "a later active dispatch may explicitly signal retained managed state"
    );
    executor.shutdown_blocking();
}

async fn check_same_dispatch_promise(runtime: GuestRuntime) {
    let (executor, module) = cleanup_executor(runtime, Arc::new(PendingWork::default()), "/timer");
    let completed = dispatch_at_idle(&executor, &module, "/promise-complete").await;
    assert!(
        completed.slices > 1,
        "a callback chain must yield between bounded batches"
    );
    assert_eq!(
        String::from_utf8_lossy(&completed.body),
        "1:1",
        "an awaited continuation completed within its own dispatch must run once"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "the positive control must also need no native future"
    );
    let observed = dispatch_at_idle(&executor, &module, "/observe").await;
    assert_eq!(
        observed.instance, completed.instance,
        "the positive control must observe the same guest"
    );
    assert_eq!(
        String::from_utf8_lossy(&observed.body),
        "2:1",
        "the completed continuation must not run twice"
    );
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dormant_interpreted_promise_can_be_signalled_by_a_later_active_dispatch() {
    check_dormant_promise(GuestRuntime::Mono).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interpreted_promise_can_resume_work_within_its_own_dispatch() {
    check_same_dispatch_promise(GuestRuntime::Mono).await;
}

async fn check_idle_socket_reuse(runtime: GuestRuntime) {
    let (executor, module) = cleanup_executor(runtime, Arc::new(PendingWork::default()), "/timer");
    let retained = dispatch_at_idle(&executor, &module, "/idle-socket").await;
    assert_eq!(
        retained.body.as_ref(),
        b"retained",
        "the fixture must retain an owned native socket"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "an idle socket must not own pending guest work"
    );
    let observed = dispatch_at_idle(&executor, &module, "/read-idle-socket").await;
    assert_eq!(
        observed.instance, retained.instance,
        "an idle native handle must not force eviction"
    );
    assert_eq!(
        observed.body.as_ref(),
        b"2:True",
        "the reused guest must retain its socket and configuration"
    );
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_interpreted_socket_does_not_prevent_clean_guest_reuse() {
    check_idle_socket_reuse(GuestRuntime::Mono).await;
}

fn upload_executor() -> (Arc<ExecutionEngine>, Revision) {
    let (engine, template) = shared_runtime();
    let module = Revision::new("managed-upload", "v1");
    let template = template
        .clone()
        .with_application_files(managed::files("isoplane_guest_dotnet_upload"))
        .expect("the upload fixture must bind its application files");
    let activator = ActivationImage::new(engine.clone(), template, module.clone());
    let (executor, _) = execution::start_resolving(
        isoplane_harness::fakes::execution_config("managed-upload"),
        "93.184.216.34:80",
    );
    executor
        .register_module(
            "tenant",
            Arc::new(activator),
            execution::manifest("managed-upload"),
        )
        .expect("the upload module must register");
    (executor, module)
}

/// An upload whose next bytes never arrive.
struct StalledUpload;
#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for StalledUpload {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        std::future::pending().await
    }
}

struct UploadChunk(Option<Vec<u8>>);

#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for UploadChunk {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        Ok(self.0.take())
    }
}

/// An upload with no bytes.
struct EmptyUpload;
#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for EmptyUpload {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        Ok(None)
    }
}

struct AnnouncedStall(Option<tokio::sync::oneshot::Sender<()>>);

#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for AnnouncedStall {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        if let Some(entered) = self.0.take() {
            entered
                .send(())
                .expect("the test waits for the upload read");
        }
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_uploads_leave_buffer_space_for_available_data_on_the_same_instance() {
    let (executor, _) = upload_executor();
    let mut stalled = Vec::new();
    for _ in 0..2 {
        let (entered, reading) = tokio::sync::oneshot::channel();
        let request_executor = executor.clone();
        stalled.push(tokio::spawn(async move {
            upload(
                &request_executor,
                "/",
                Box::new(AnnouncedStall(Some(entered))),
            )
            .await
        }));
        tokio::time::timeout(Duration::from_secs(10), reading)
            .await
            .expect("the upload starts reading")
            .expect("read notification");
    }
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        upload(
            &executor,
            "/",
            Box::new(UploadChunk(Some(b"available".to_vec()))),
        ),
    )
    .await
    .expect("slow clients must not reserve the entire result buffer");
    assert_eq!(result, "stream:YXZhaWxhYmxl");
    assert_eq!(
        executor.resident_ids().len(),
        1,
        "all three requests share the buffer"
    );
    for task in stalled {
        task.abort();
        assert!(task
            .await
            .expect_err("stalled caller cancelled")
            .is_cancelled());
    }
    executor.shutdown_blocking();
}

async fn upload(
    executor: &Arc<ExecutionEngine>,
    path: &str,
    body: Box<dyn isoplane_contracts::streams::BodyReader>,
) -> String {
    use isoplane_contracts::dispatch::Invocation;
    use isoplane_contracts::dispatch::InvocationDispatcher;
    use isoplane_contracts::identity::CodeTier;
    let target = executor
        .local_target(
            &isoplane_contracts::identity::Revision::new("managed-upload", "v1"),
            CodeTier::Fast,
        )
        .unwrap()
        .pin(Arc::new(()))
        .unwrap();
    let request = HttpRequest {
        method: "POST".into(),
        url: format!("https://upload.test{path}"),
        path: path.into(),
        query: vec![],
        headers: vec![],
    };
    let permit = isoplane_contracts::dispatch::WorkPermit::hold(&target, Box::new(()));
    let mut response = InvocationDispatcher::dispatch(
        executor.as_ref(),
        target,
        Invocation::http(
            isoplane_contracts::identity::InvocationId::issue().unwrap(),
            request.into(),
            isoplane_contracts::streams::Upload {
                possible: true,
                reader: body,
            },
            permit,
        ),
        Default::default(),
        Default::default(),
    )
    .await
    .expect("dispatch admitted")
    .reply()
    .await
    .expect("reply stream")
    .expect("the upload dispatch must answer");
    assert_eq!(response.head.status, 200, "{path} must complete normally");
    let mut text = Vec::new();
    while let Some(chunk) = response.body.read().await.expect("the response body") {
        text.extend(chunk);
    }
    String::from_utf8(text).expect("a text response")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_body_read_left_after_the_response_fails_instead_of_waiting_forever() {
    let (executor, module) = upload_executor();
    assert_eq!(
        upload(&executor, "/leave-read", Box::new(StalledUpload)).await,
        "left",
        "the handler responds while its read of the upload is pending"
    );
    wait_until_idle(&executor, &module).await;
    assert_eq!(
        upload(&executor, "/left-read", Box::new(EmptyUpload)).await,
        "failed",
        "a read the response has ended must fail, so the code awaiting it can finish"
    );
    executor.shutdown_blocking();
}

struct ObservedUploadDrop(Option<tokio::sync::oneshot::Sender<()>>);

#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for ObservedUploadDrop {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        std::future::pending().await
    }
}

impl Drop for ObservedUploadDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            sender
                .send(())
                .expect("the test still waits for upload release");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_pending_managed_upload_read_releases_the_operation_and_keeps_the_instance() {
    let (executor, module) = upload_executor();
    let (dropped, released) = tokio::sync::oneshot::channel();
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        upload(
            &executor,
            "/cancel-read",
            Box::new(ObservedUploadDrop(Some(dropped))),
        ),
    )
    .await
    .expect("cancellation must settle the pending read");
    assert_eq!(response, "cancelled");
    tokio::time::timeout(Duration::from_secs(30), released)
        .await
        .expect("the cancelled upload must be released")
        .expect("upload release signal");
    wait_until_idle(&executor, &module).await;
    let before = executor.resident_ids();
    assert_eq!(before.len(), 1);
    assert_eq!(
        upload(&executor, "/", Box::new(EmptyUpload)).await,
        "stream:"
    );
    wait_until_idle(&executor, &module).await;
    assert_eq!(executor.resident_ids(), before);
    assert_eq!(
        upload(
            &executor,
            "/cancel-then-read",
            Box::new(UploadChunk(Some(b"abcdefgh".to_vec())))
        )
        .await,
        "resumed:YWJjZGVmZ2g=",
        "a smaller subsequent read preserves cancelled completion bytes"
    );
    executor.shutdown_blocking();
}
