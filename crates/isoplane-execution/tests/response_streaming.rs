// Production daemon policy is qualified on its Linux deployment platform.
#![cfg(target_os = "linux")]

use isoplane_harness::execution;
use isoplane_test_support::WAT_DISPATCH_ID;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::dispatch::Invocation;
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::guest::invocation::{HttpRequest, ResponseHead};
use isoplane_contracts::identity::CodeTier;
use isoplane_contracts::streams::{Disposition, Reply};
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine};
use isoplane_sandbox::wasm_sandbox::{SandboxProfile, WasmSandbox};
use {
    isoplane_contracts::identity::Revision,
    isoplane_sandbox::wasm_sandbox::testing::ActivationImage,
};

/// A request without content.
struct NoUpload;

#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for NoUpload {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        Ok(None)
    }
}

async fn response(after_finish: &str) -> (Arc<ExecutionEngine>, Reply) {
    response_program(
        &format!(
            "(call $finish (call $start (i32.const 1024) (i32.const {{head_len}}) (call $dispatch_id (local.get 0)))) {after_finish}"
        ),
        "unreachable",
    )
    .await
}

async fn response_program(handle: &str, wake: &str) -> (Arc<ExecutionEngine>, Reply) {
    response_program_with(
        isoplane_harness::fakes::execution_config("response-boundary"),
        Box::new(()),
        handle,
        wake,
    )
    .await
}

async fn response_program_with(
    config: ExecutionConfig,
    dispatch_permit: Box<dyn Send + Sync>,
    handle: &str,
    wake: &str,
) -> (Arc<ExecutionEngine>, Reply) {
    let head = postcard::to_allocvec(&ResponseHead {
        status: 200,
        headers: vec![],
        body: b"A".to_vec(),
        streaming: true,
    })
    .expect("the response head must encode");
    let encoded = isoplane_test_support::wat_bytes(&head);
    let handle = handle.replace("{head_len}", &head.len().to_string());
    let wasm = wat::parse_str(format!(
        r#"(module
        (import "isoplane" "resp_new" (func $start (param i32 i32 i64) (result i32)))
        (import "isoplane" "resp_finish" (func $finish (param i32)))
        (import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))
        {WAT_DISPATCH_ID}
        (memory (export "memory") 2 2)
        (global $timer_id (mut i64) (i64.const 0))
        (data (i32.const 1024) "{encoded}")
        (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            {handle})
        (func (export "isoplane_wake") (param $id i64) (param i32 i32) (result i64) {wake})
    )"#
    ))
    .expect("the fixture must encode canonical imports");
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            pooling: false,
            ..Default::default()
        })
        .expect("real engine"),
    );
    let module = Revision::new("response", "v1");
    let activator = Arc::new(
        engine
            .load_template(&wasm)
            .map(|template| ActivationImage::new(engine, template, module))
            .expect("real response guest"),
    );
    let (executor, _) = execution::start_resolving(config, "93.184.216.34:80");
    executor
        .register_module("owner", activator, execution::manifest("response"))
        .expect("register response guest");
    let target = executor
        .local_target(
            &isoplane_contracts::identity::Revision::new("response", "v1"),
            CodeTier::Fast,
        )
        .unwrap()
        .pin(Arc::new(()))
        .unwrap();
    let permit = isoplane_contracts::dispatch::WorkPermit::hold(&target, dispatch_permit);
    let exchange = InvocationDispatcher::dispatch(
        executor.as_ref(),
        target,
        Invocation::http(
            isoplane_contracts::identity::InvocationId::issue().unwrap(),
            (HttpRequest {
                method: "GET".into(),
                url: "http://app.example/".into(),
                path: "/".into(),
                query: vec![],
                headers: vec![],
            })
            .into(),
            isoplane_contracts::streams::Upload {
                possible: false,
                reader: Box::new(NoUpload),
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
    .expect("response headers");
    (executor, exchange)
}

#[tokio::test]
async fn dispatch_admission_follows_guest_completion_with_an_unread_response() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (permit, mut released) = tokio::sync::oneshot::channel::<()>();
        let (executor, mut response) = response_program_with(
            isoplane_harness::fakes::execution_config("admission"),
            Box::new(permit),
            "(drop (call $start (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0))))
             (global.set $timer_id (call $timer (i64.const 600000))) (i64.const 1)",
            "(i64.const 0)",
        ).await;
        assert!(matches!(released.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
        let instance = executor.resident_ids()[0];
        let slot = executor.slot(instance).unwrap();
        let timer = loop {
            let timers = executor.futures().pending_of_dispatch(instance, slot.test_context().dispatch_id().number(), "clock_deadline_in");
            if let Some(id) = timers.first() { break *id; }
            tokio::task::yield_now().await;
        };
        executor.complete_future(timer, isoplane_contracts::guest::result::ResultRecord::Ok(vec![]));
        released.await.expect_err("dispatch completion must drop the admission permit");
        assert_eq!(response.body.read().await.unwrap(), Some(b"A".to_vec()));
        executor.shutdown_blocking();
    }).await.expect("dispatch should complete while the body is unread");
}

#[tokio::test]
async fn finishing_a_response_hands_pending_work_to_background() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (executor, mut response) = response_program(
            "(call $finish (call $start (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0)))) (drop (call $timer (i64.const 0))) (i64.const 1)",
            "(i64.const 0)",
        ).await;
        let mut body = vec![];
        while let Some(chunk) = response
            .body
            .read()
            .await
            .expect("the response must settle independently of the background wake")
        {
            body.extend(chunk);
        }
        assert_eq!(
            body, b"A",
            "the completed response must deliver its initial body"
        );
        while executor.counters().measured_dispatches() < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            executor.futures().live_futures(),
            0,
            "the background wake must consume the retained timer"
        );
        assert_eq!(executor.resident_ids().len(), 1, "background completion keeps the instance warm");
        executor.shutdown_blocking();
    })
    .await
    .expect("response completion must not hang");
}

#[tokio::test]
async fn a_trap_after_finish_in_the_same_hot_slice_cannot_publish_successful_eof() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (executor, mut response) = response("unreachable").await;
        loop {
            match response.body.read().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("resp_finish must not publish successful EOF before the trapping hot slice settles"),
                Err(_) => break,
            }
        }
        executor.shutdown_blocking();
    }).await.expect("the trapping response must not hang");
}

#[tokio::test]
async fn suppressing_a_response_body_keeps_leftover_work_running() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (executor, response) = response_program(
            "(drop (call $start (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0))))
             (global.set $timer_id (call $timer (i64.const 600000))) (i64.const 1)",
            "(if (i64.ne (local.get $id) (global.get $timer_id)) (then unreachable))
             (i64.const 0)",
        )
        .await;
        response
            .body
            .finish(Disposition::NoBody)
            .await
            .expect("successful body suppression");
        let ids = executor.resident_ids();
        assert_eq!(ids.len(), 1);
        let instance = ids[0];
        let slot = executor.slot(instance).expect("response instance");
        let dispatch = slot.test_context().dispatch_id();
        let timers = executor
            .futures()
            .pending_of_dispatch(instance, dispatch.number(), "clock_deadline_in");
        assert_eq!(timers.len(), 1);
        executor.complete_future(timers[0], isoplane_contracts::guest::result::ResultRecord::Ok(vec![]));
        while executor.counters().measured_dispatches() == 0 {
            tokio::task::yield_now().await;
        }
        assert!(
            executor.slot(instance).is_some(),
            "body suppression must not cancel the guest and trigger its trapping cancellation wake"
        );
        assert_eq!(executor.metrics().cancellation_grace_kills, 0);
        assert_eq!(executor.futures().live_futures(), 0);
        executor.shutdown_blocking();
    })
    .await
    .expect("bodyless response and leftover work must settle");
}

#[tokio::test]
async fn a_nonreturning_background_callback_is_killed_after_its_request_completes() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let config = ExecutionConfig {
            slice_wall_ms_cap: 50,
            ..isoplane_harness::fakes::execution_config("background-hard-stop")
        };
        let (executor, mut response) = response_program_with(config, Box::new(()),
            "(call $finish (call $start (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0)))) (drop (call $timer (i64.const 0))) (i64.const 1)",
            "(loop $spin (br $spin)) (i64.const 0)",
        ).await;
        let mut body = Vec::new();
        while let Some(chunk) = response.body.read().await.expect("completed response") {
            body.extend(chunk);
        }
        assert_eq!(body, b"A");
        while !executor.resident_ids().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(executor.metrics().budget_kills, 1);
        assert_eq!(executor.futures().live_futures(), 0);
        executor.shutdown_blocking();
    }).await.expect("the background hard stop must evict the spinning instance");
}
