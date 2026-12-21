use isoplane_contracts::identity::DispatchId;
use isoplane_harness::execution;
use isoplane_test_support::WAT_DISPATCH_ID;

use std::mem::size_of;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::config::GuestMemoryBytes;
use isoplane_contracts::guest::invocation::{HttpRequest, ResponseHead};
use isoplane_execution::execution_engine::{
    testing::{InvocationReply, RequestRoute},
    ExecutionConfig, ExecutionEngine,
};
use isoplane_sandbox::wasm_sandbox::GuestResourceLimits;
use isoplane_sandbox::wasm_sandbox::{Completion, SandboxProfile, WasmSandbox};
use isoplane_test_support::wait_for;
use {
    isoplane_contracts::identity::Revision,
    isoplane_sandbox::wasm_sandbox::testing::ActivationImage,
};

fn rig(
    memory_pages: u64,
    program: &str,
    resources: GuestResourceLimits,
) -> (Arc<ExecutionEngine>, Revision) {
    let wasm = wat::parse_str(program).expect("hostile module assembles");
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            pooling: false,
            max_memory_bytes: 2 * 65536,
            ..Default::default()
        })
        .expect("real engine"),
    );
    let module = Revision::new("host-buffers", "v1");
    let activator = Arc::new(
        engine
            .load_template(&wasm)
            .map(|template| ActivationImage::new(engine, template, module.clone()))
            .expect("hostile guest passes the real validator"),
    );
    let (executor, _) = execution::start_resolving(
        ExecutionConfig {
            guest_resources: resources,
            ..isoplane_harness::fakes::execution_config("host-buffers")
        },
        "93.184.216.34:80",
    );
    let mut manifest = execution::manifest("host-buffers");
    manifest.guest_memory_bytes =
        Some(GuestMemoryBytes::new(memory_pages * 65536).expect("whole-page allowance"));
    executor
        .register_module("owner", activator, manifest)
        .expect("register hostile guest");
    (executor, module)
}

fn dispatch(executor: &ExecutionEngine, module: &Revision) -> InvocationReply {
    let record = executor.http_record(
        module,
        HttpRequest {
            method: "GET".into(),
            url: "http://app.example/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        },
    );
    executor
        .dispatch_blocking(
            module,
            RequestRoute::Handler { route: "/".into() },
            record,
            Duration::from_secs(10),
        )
        .expect("hostile dispatch completes without hanging")
}

#[test]
fn repeated_trace_names_and_empty_spans_are_bounded_and_released_between_warm_requests() {
    for (name_len, resources) in [
        (
            3,
            GuestResourceLimits {
                trace_spans: 8,
                trace_name_bytes: 6,
                ..Default::default()
            },
        ),
        (
            0,
            GuestResourceLimits {
                trace_spans: 2,
                trace_name_bytes: 1024,
                ..Default::default()
            },
        ),
    ] {
        // This test needs four requests on one store. Give the one-page
        // guest room below the retirement threshold.
        let (executor, module) = rig(
            2,
            &format!(
                r#"(module
            (import "isoplane" "trace_span_begin" (func $begin (param i32 i32) (result i32)))
            (memory (export "memory") 1 1)
            (data (i32.const 1024) "abc")
            (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
            (func (export "isoplane_handle") (param i32 i32) (result i64)
                (local $n i32)
                (loop $again
                    (if (i32.eqz (call $begin (i32.const 1024) (i32.const {name_len}))) (then unreachable))
                    (local.set $n (i32.add (local.get $n) (i32.const 1)))
                    (br_if $again (i32.lt_u (local.get $n) (i32.const 2))))
                (if (call $begin (i32.const 1024) (i32.const {name_len})) (then unreachable))
                (i64.const 0))
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#
            ),
            resources,
        );
        let mut instance = None;
        for _ in 0..4 {
            let result = dispatch(&executor, &module);
            assert_eq!(
                result.completion,
                Completion::Done,
                "the third span is refused, and each warm request gets fresh capacity"
            );
            if let Some(previous) = instance {
                assert_eq!(
                    result.instance, previous,
                    "cleanup occurs on the same warm instance"
                );
            }
            instance = Some(result.instance);
            assert!(
                wait_for(
                    || executor.idle_instances(&module) == Some(1),
                    Duration::from_secs(10)
                ),
                "the completed instance never returned to its warm pool"
            );
        }
        executor.shutdown_blocking();
    }
}

#[test]
fn repeating_a_small_response_write_cannot_exceed_the_effective_application_buffer_ceiling() {
    let head = postcard::to_allocvec(&ResponseHead {
        status: 200,
        headers: vec![],
        body: vec![],
        streaming: false,
    })
    .expect("encode response head");
    let encoded = isoplane_test_support::wat_bytes(&head);
    // Inspect the charge after the store goes idle. A one-page guest
    // needs a second page of allowance to qualify for warm reuse.
    const PAGES: u64 = 2;
    const LIMIT: usize = PAGES as usize * isoplane_contracts::guest::WASM_PAGE_SIZE;
    let (executor, module) = rig(
        PAGES,
        &format!(
            r#"(module
        (import "isoplane" "resp_new" (func $new (param i32 i32 i64) (result i32)))
        (import "isoplane" "resp_write" (func $write (param i32 i32 i32) (result i64)))
        (import "isoplane" "resp_finish" (func $finish (param i32)))
        {WAT_DISPATCH_ID}
        (memory (export "memory") 1 1)
        (data (i32.const 1024) "{encoded}")
        (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            (local $response i32) (local $n i32)
            (local.set $response (call $new (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0))))
            (loop $again
                (drop (call $write (local.get $response) (i32.const 8192) (i32.const 4096)))
                (local.set $n (i32.add (local.get $n) (i32.const 1)))
                (br_if $again (i32.lt_u (local.get $n) (i32.const 48))))
            (call $finish (local.get $response))
            (i64.shl (i64.extend_i32_u (local.get $response)) (i64.const 32)))
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#,
            head_len = head.len()
        ),
        GuestResourceLimits::default(),
    );
    let result = dispatch(&executor, &module);
    assert_eq!(
        result.completion,
        Completion::Done,
        "a buffered write refusal does not trap the instance"
    );
    let accepted_bytes =
        ((LIMIT - size_of::<isoplane_sandbox::wasm_sandbox::testing::Response>()) / 4096) * 4096;
    assert_eq!(
        result.body.len(),
        accepted_bytes,
        "repeating the same 4 KiB write for 192 KiB must respect the 128 KiB allowance"
    );
    assert!(
        wait_for(
            || executor.idle_instances(&module) == Some(1),
            Duration::from_secs(10)
        ),
        "the producing instance must be idle while the caller still owns the body"
    );
    let slot = executor
        .slot(result.instance)
        .expect("the producing instance");
    let mut responses = slot.test_context().test_platform().inspect_responses();
    let next_response = || ResponseHead {
        status: 200,
        headers: vec![],
        body: vec![0; 4096],
        streaming: false,
    };
    assert_eq!(
        responses.create(DispatchId::from_number(2), next_response()),
        Err(isoplane_sandbox::wasm_sandbox::testing::ResponseError::BufferLimit),
        "the requester still holds the first body"
    );
    drop(result);
    let handle = responses
        .create(DispatchId::from_number(2), next_response())
        .expect("dropping the result returns capacity to its producer");
    responses.take(handle).unwrap();
    drop(responses);
    executor.shutdown_blocking();
}

#[test]
fn repeated_response_heads_exhaust_the_configured_handle_count() {
    let head = postcard::to_allocvec(&ResponseHead {
        status: 200,
        headers: vec![],
        body: vec![],
        streaming: false,
    })
    .expect("encode response head");
    let encoded = isoplane_test_support::wat_bytes(&head);
    let (executor, module) = rig(
        1,
        &format!(
            r#"(module
        (import "isoplane" "resp_new" (func $new (param i32 i32 i64) (result i32)))
        {WAT_DISPATCH_ID}
        (memory (export "memory") 1 1)
        (data (i32.const 1024) "{encoded}")
        (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            (drop (call $new (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0))))
            (drop (call $new (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0))))
            (drop (call $new (i32.const 1024) (i32.const {head_len}) (call $dispatch_id (local.get 0))))
            (i64.const 0))
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#,
            head_len = head.len()
        ),
        GuestResourceLimits {
            response_handles: 2,
            ..Default::default()
        },
    );
    let result = dispatch(&executor, &module);
    assert_eq!(
        result.completion,
        Completion::Trapped,
        "synchronous response allocation failure is contained as a guest trap"
    );
    executor.shutdown_blocking();
}

/// Two requests share one instance. The second finishes by naming the response
/// the first created. It must not receive that response, and the first must
/// still be answered with it.
#[test]
fn completion_cannot_select_another_live_requests_response() {
    let head = postcard::to_allocvec(&ResponseHead {
        status: 201,
        headers: vec![("x-owner".into(), "first".into())],
        body: b"first".to_vec(),
        streaming: false,
    })
    .expect("head");
    let encoded = isoplane_test_support::wat_bytes(&head);
    // The first call opens a response and waits on a timer that outlasts the
    // test. The second call asks the host to resume the first request, then
    // completes with the first request's handle. The resumed first request
    // completes with that same handle, which it owns.
    let (executor, module) = rig(
        2,
        &format!(
            r#"(module
        (import "isoplane" "resp_new" (func $new (param i32 i32 i64) (result i32)))
        (import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))
        (import "isoplane" "dispatch_ready" (func $resume (param i64) (result i64)))
        {WAT_DISPATCH_ID}
        (memory (export "memory") 1 1)
        (global $owner (mut i64) (i64.const 0))
        (global $response (mut i32) (i32.const 0))
        (data (i32.const 1024) "{encoded}")
        (func $done (result i64)
            (i64.shl (i64.extend_i32_u (global.get $response)) (i64.const 32)))
        (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 4096))
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            (if (i32.eqz (global.get $response)) (then
                (global.set $owner (call $dispatch_id (local.get 0)))
                (global.set $response
                    (call $new (i32.const 1024) (i32.const {length}) (global.get $owner)))
                (drop (call $timer (i64.const 30000)))
                (return (i64.const 1))))
            (if (i64.eqz (call $resume (global.get $owner))) (then unreachable))
            (call $done))
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (call $done)))"#,
            length = head.len()
        ),
        GuestResourceLimits::default(),
    );
    let first = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            executor.http_record(
                &module,
                HttpRequest {
                    method: "GET".into(),
                    url: "http://app.example/".into(),
                    path: "/".into(),
                    query: vec![],
                    headers: vec![],
                },
            ),
        )
        .expect("first request");
    assert!(
        wait_for(
            || executor
                .resident_ids()
                .first()
                .is_some_and(|id| executor.slot(*id).is_some_and(|slot| slot.parks() > 0)),
            Duration::from_secs(10)
        ),
        "the first request never parked"
    );

    let second = dispatch(&executor, &module);
    assert_eq!(
        executor.metrics().served_shared,
        1,
        "the second request must join the instance the first is waiting on"
    );
    assert_eq!(
        (second.status, second.completion),
        (500, Completion::Failed),
        "a request that completes with another request's response must fail: {second:?}"
    );
    assert!(
        second.headers.is_empty() && second.body.as_ref() != b"first",
        "nothing of the first request's response may reach the second: {second:?}"
    );

    let first = first
        .recv_timeout(Duration::from_secs(10))
        .expect("the first request must still complete");
    assert_eq!(
        (first.status, first.completion),
        (201, Completion::Done),
        "the first request must still be answered: {first:?}"
    );
    assert_eq!(
        (first.headers.as_slice(), first.body.as_ref()),
        (
            [("x-owner".to_string(), "first".to_string())].as_slice(),
            b"first".as_slice()
        ),
        "the first request must receive the response it created, intact"
    );
    executor.shutdown_blocking();
}
