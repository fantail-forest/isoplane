use isoplane_harness::execution;
use isoplane_test_support::WAT_DISPATCH_ID;

use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::guest::result::{FutureError, ResultRecord, WakeRecord};
use isoplane_execution::execution_engine::testing::RequestRoute;
use isoplane_sandbox::wasm_sandbox::{Completion, SandboxProfile, WasmSandbox};
use std::sync::Arc;
use std::time::Duration;
use {
    isoplane_contracts::identity::Revision,
    isoplane_sandbox::wasm_sandbox::testing::ActivationImage,
};

#[test]
fn request_body_reads_reject_zero_and_negative_sizes_through_the_real_import() {
    for max_bytes in [0, -1] {
        let module = Revision::new("read-size", "v1");
        let (executor, _) = execution::start_resolving(
            isoplane_harness::fakes::execution_config("read-size"),
            "93.184.216.34:80",
        );
        let request = executor.http_record(
            &module,
            HttpRequest {
                method: "POST".into(),
                url: "http://upload.test/".into(),
                path: "/".into(),
                query: vec![],
                headers: vec![],
            },
        );
        // The wake for the refused read must carry the canonical Denied
        // result; its message, encoded last, is not compared.
        let mut denied = postcard::to_allocvec(&WakeRecord {
            dispatch: request.dispatch_id.number(),
            result: ResultRecord::Err(FutureError::Denied(String::new())),
        })
        .expect("canonical denied wake");
        denied.pop();
        let checks: String = denied
            .iter()
            .enumerate()
            .map(|(offset, byte)| {
                format!(
                    "(if (i32.ne (i32.load8_u offset={offset} (local.get $ptr)) (i32.const {byte})) (then unreachable))"
                )
            })
            .collect();
        let wasm = wat::parse_str(format!(
            r#"(module
          (import "isoplane" "req_body_read" (func $read (param i32 i64) (result i64)))
          {WAT_DISPATCH_ID}
        (memory (export "memory") 2 2)
          (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
          (func (export "isoplane_handle") (param i32 i32) (result i64)
            (drop (call $read (i32.const {max_bytes}) (call $dispatch_id (local.get 0)))) (i64.const 1))
          (func (export "isoplane_wake") (param i64) (param $ptr i32) (param i32) (result i64)
            {checks}
            (i64.const 0))
        )"#
        ))
        .expect("the hostile read-size fixture must encode");
        let engine = Arc::new(
            WasmSandbox::new(SandboxProfile {
                pooling: false,
                ..Default::default()
            })
            .expect("real engine"),
        );
        let activator = Arc::new(
            engine
                .load_template(&wasm)
                .map(|template| ActivationImage::new(engine, template, module.clone()))
                .expect("optional request import must link"),
        );
        executor
            .register_module("owner", activator, execution::manifest("read-size"))
            .expect("register hostile read guest");
        let result = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                request,
                Duration::from_secs(10),
            )
            .expect("invalid read must settle");
        assert_eq!(result.completion, Completion::Done, "read size {max_bytes} must return the canonical Denied result instead of EOF or a huge read");
        executor.shutdown_blocking();
    }
}

struct UnreadUpload(Option<tokio::sync::oneshot::Sender<()>>);
impl Drop for UnreadUpload {
    fn drop(&mut self) {
        if let Some(dropped) = self.0.take() {
            dropped
                .send(())
                .expect("the test must observe upload disposal");
        }
    }
}
#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for UnreadUpload {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        panic!("an early response must not drain unread upload content")
    }
}

fn response_executor(
    imports: &str,
    before_response: &str,
) -> Arc<isoplane_execution::execution_engine::ExecutionEngine> {
    use isoplane_contracts::guest::invocation::ResponseHead;
    let head = postcard::to_allocvec(&ResponseHead {
        status: 204,
        headers: vec![],
        body: vec![],
        streaming: false,
    })
    .expect("canonical early response");
    let encoded = isoplane_test_support::wat_bytes(&head);
    let wasm = wat::parse_str(format!(r#"(module
        {imports}
        (import "isoplane" "resp_new" (func $response (param i32 i32 i64) (result i32)))
        {WAT_DISPATCH_ID}
        (memory (export "memory") 2 2)
        (data (i32.const 1024) "{encoded}")
        (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
        (func (export "isoplane_handle") (param $ptr i32) (param $len i32) (result i64)
            {before_response}
            (i64.shl (i64.extend_i32_u (call $response (i32.const 1024) (i32.const {}) (call $dispatch_id (local.get 0)))) (i64.const 32)))
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) unreachable)
    )"#, head.len())).expect("early response fixture");
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            pooling: false,
            ..Default::default()
        })
        .expect("real engine"),
    );
    let module = Revision::new("early-upload", "v1");
    let activator = Arc::new(
        engine
            .load_template(&wasm)
            .map(|template| ActivationImage::new(engine, template, module))
            .expect("upload-aware guest"),
    );
    let (executor, _) = execution::start_resolving(
        isoplane_harness::fakes::execution_config("early-upload"),
        "93.184.216.34:80",
    );
    executor
        .register_module("owner", activator, execution::manifest("early-upload"))
        .expect("register early response guest");
    executor
}

#[tokio::test]
async fn an_early_response_releases_the_unread_upload_at_dispatch_settlement() {
    use isoplane_contracts::dispatch::Invocation;
    use isoplane_contracts::dispatch::InvocationDispatcher;
    use isoplane_contracts::identity::CodeTier;
    let executor = response_executor("", "");
    let (dropped, disposal) = tokio::sync::oneshot::channel();
    let target = executor
        .local_target(
            &isoplane_contracts::identity::Revision::new("early-upload", "v1"),
            CodeTier::Fast,
        )
        .unwrap()
        .pin(Arc::new(()))
        .unwrap();
    let permit = isoplane_contracts::dispatch::WorkPermit::hold(&target, Box::new(()));
    let mut response = InvocationDispatcher::dispatch(
        executor.as_ref(),
        target,
        Invocation::http(
            isoplane_contracts::identity::InvocationId::issue().unwrap(),
            (HttpRequest {
                method: "POST".into(),
                url: "http://upload.test/".into(),
                path: "/".into(),
                query: vec![],
                headers: vec![],
            })
            .into(),
            isoplane_contracts::streams::Upload {
                possible: true,
                reader: Box::new(UnreadUpload(Some(dropped))),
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
    .expect("early response headers");
    assert_eq!(
        response.head.status, 204,
        "the guest can respond without consuming the upload"
    );
    assert!(
        response
            .body
            .read()
            .await
            .expect("early response EOF")
            .is_none(),
        "the response has no body"
    );
    tokio::time::timeout(Duration::from_secs(10), disposal)
        .await
        .expect("dispatch settlement must promptly release unread upload ownership")
        .expect("the actual upload body must be dropped before executor shutdown");
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.counters().measured_dispatches() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dispatch settlement must finish after disposing the upload");
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "settling the early response leaves no request futures behind"
    );
    executor.shutdown_blocking();
}

struct UploadChunks(std::collections::VecDeque<Vec<u8>>);
#[async_trait::async_trait]
impl isoplane_contracts::streams::BodyReader for UploadChunks {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        Ok(self.0.pop_front())
    }
}

#[tokio::test]
async fn a_metadata_only_guest_distinguishes_unknown_length_empty_uploads_from_bodyless_requests() {
    use isoplane_contracts::dispatch::Invocation;
    use isoplane_contracts::dispatch::InvocationDispatcher;
    use isoplane_contracts::identity::CodeTier;
    for can_have_body in [true, false] {
        let executor = response_executor(
            r#"(import "isoplane" "req_body_can_have_body" (func $has_body (param i64) (result i32)))"#,
            &format!(
                "(if (i32.ne (call $has_body (call $dispatch_id (local.get 0))) (i32.const {})) (then unreachable))",
                u8::from(can_have_body)
            ),
        );
        let target = executor
            .local_target(
                &isoplane_contracts::identity::Revision::new("early-upload", "v1"),
                CodeTier::Fast,
            )
            .unwrap()
            .pin(Arc::new(()))
            .unwrap();
        let permit = isoplane_contracts::dispatch::WorkPermit::hold(&target, Box::new(()));
        let mut response = InvocationDispatcher::dispatch(
            executor.as_ref(),
            target,
            Invocation::http(
                isoplane_contracts::identity::InvocationId::issue().unwrap(),
                (HttpRequest {
                    method: "POST".into(),
                    url: "http://upload.test/".into(),
                    path: "/".into(),
                    query: vec![],
                    headers: vec![],
                })
                .into(),
                isoplane_contracts::streams::Upload {
                    possible: can_have_body,
                    reader: Box::new(UploadChunks(Default::default())),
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
        .expect("a guest that only asks about framing must be answered");
        assert_eq!(
            response.head.status, 204,
            "the guest must distinguish empty unknown-length content from a bodyless request"
        );
        assert!(
            response
                .body
                .read()
                .await
                .expect("metadata response completes")
                .is_none(),
            "the metadata probe response remains bodyless"
        );
        executor.shutdown_blocking();
    }
}
