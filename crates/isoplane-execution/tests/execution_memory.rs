use isoplane_harness::execution;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::config::GuestMemoryBytes;
use isoplane_execution::execution_engine::testing::RequestRoute;
use isoplane_sandbox::wasm_sandbox::{Completion, SandboxProfile, WasmSandbox};
use isoplane_test_support::wait_for;
use {
    isoplane_contracts::identity::Revision,
    isoplane_sandbox::wasm_sandbox::testing::ActivationImage,
};

const PAGE: u64 = 65536;

/// Grows a one-page guest by `grow_pages`, checks memory.grow's result, and
/// how many instances were retired for passing their memory limit.
fn dispatch_growth(
    memory_override: Option<u64>,
    engine_bytes: u64,
    grow_pages: u64,
    expected_growth: i32,
    expected_retirements: u64,
) {
    let wasm = wat::parse_str(format!(
        r#"(module
            (memory (export "memory") 1)
            (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
            (func (export "isoplane_handle") (param i32 i32) (result i64)
                (if (i32.ne (memory.grow (i32.const {grow_pages})) (i32.const {expected_growth}))
                    (then unreachable))
                i64.const 0)
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0))"#
    ))
    .expect("memory growth fixture assembles");
    for pooling in [false, true] {
        let engine = Arc::new(
            WasmSandbox::new(SandboxProfile {
                pooling,
                max_instances: 2,
                max_memory_bytes: engine_bytes,
                guard_size_bytes: 65536,
                ..Default::default()
            })
            .expect("engine accepts memory capacity"),
        );
        let module = Revision::new("memory-budget", "v1");
        let activator = Arc::new(
            engine
                .load_template(&wasm)
                .map(|template| ActivationImage::new(engine, template, module.clone()))
                .expect("small initial memory fits the engine"),
        );
        let (executor, _) = execution::start_resolving(
            isoplane_harness::fakes::execution_config("memory-budget"),
            "93.184.216.34:80",
        );
        let mut manifest = execution::manifest("memory-budget");
        manifest.guest_memory_bytes = memory_override
            .map(|bytes| GuestMemoryBytes::new(bytes).expect("override is a valid memory size"));
        executor
            .register_module("tenant", activator, manifest)
            .expect("application registers");
        let request = isoplane_contracts::guest::HttpRequest {
            method: "GET".into(),
            url: "http://app.example/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        };
        let result = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                executor.http_record(&module, request),
                Duration::from_secs(10),
            )
            .expect("memory refusal remains in the guest");
        assert_eq!(
            result.completion,
            Completion::Done,
            "memory.grow must observe the application ceiling under either allocator"
        );
        assert_eq!(
            executor.metrics().memory_limit_retirements,
            expected_retirements,
            "an instance retires when its memory reaches its limit"
        );
        if expected_retirements > 0 {
            assert!(
                wait_for(
                    || executor.slot(result.instance).is_none(),
                    Duration::from_secs(10)
                ),
                "a retired instance must be discarded once its dispatch ends"
            );
        }
        executor.shutdown_blocking();
        drop(executor);
    }
}

#[test]
fn a_guest_without_a_declared_maximum_cannot_grow_past_its_limits_ceiling() {
    let limit = isoplane_contracts::config::Limits::default().instance_memory_max;
    let ceiling = isoplane_contracts::config::memory_ceiling_bytes(limit);
    // The engine could hold twice the application's limit, so only the ceiling refuses.
    dispatch_growth(None, 2 * limit, ceiling / PAGE, -1, 0);
}

#[test]
fn a_guest_may_grow_past_its_limit_up_to_its_ceiling_and_its_instance_is_retired() {
    let limit = isoplane_contracts::config::Limits::default().instance_memory_max;
    let ceiling = isoplane_contracts::config::memory_ceiling_bytes(limit);
    dispatch_growth(None, 2 * limit, ceiling / PAGE - 1, 1, 1);
}

#[test]
fn an_operator_memory_override_allows_growth_above_the_default_budget() {
    let ceiling = isoplane_contracts::config::Limits::default().instance_memory_max;
    dispatch_growth(Some(2 * ceiling), 2 * ceiling, ceiling / PAGE, 1, 0);
}

#[test]
fn the_engine_capacity_still_bounds_a_larger_application_override() {
    let ceiling = isoplane_contracts::config::Limits::default().instance_memory_max;
    dispatch_growth(Some(2 * ceiling), ceiling, ceiling / PAGE, -1, 0);
}

#[test]
fn a_template_larger_than_the_application_budget_is_refused_at_activation() {
    // One page more than the configured application limit allows, within the engine.
    let ceiling = isoplane_contracts::config::Limits::default().instance_memory_max;
    let wasm = wat::parse_str(format!(
        r#"(module
        (memory (export "memory") {})
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0))"#,
        ceiling / PAGE + 1
    ))
    .expect("large template fixture assembles");
    for pooling in [false, true] {
        let engine = WasmSandbox::new(SandboxProfile {
            pooling,
            max_instances: 2,
            max_memory_bytes: 2 * ceiling,
            guard_size_bytes: 65536,
            ..Default::default()
        })
        .expect("engine fits template");
        let template = engine
            .load_template(&wasm)
            .expect("template fits the engine capacity");
        let context = Arc::new(isoplane_harness::fakes::instance_ctx(
            isoplane_contracts::identity::InstanceId(1),
            isoplane_contracts::config::Limits::default(),
        ));
        assert!(
            engine
                .open_fixture(
                    &template,
                    Box::new(
                        isoplane_execution::execution_engine::testing::LivePlatform::new(context)
                    )
                )
                .is_err(),
            "an oversized template cannot bypass the application's memory budget during activation"
        );
    }
}

#[test]
fn a_dispatch_does_not_join_an_instance_at_its_memory_limit() {
    let (executor, _) = execution::start_resolving(
        isoplane_harness::fakes::execution_config("memory-retiring"),
        "93.184.216.34:80",
    );
    // Activation at the soft limit still serves a request, but has no join headroom.
    let mut behaviour =
        isoplane_harness::fakes::FakeBehaviour::program([isoplane_harness::fakes::Step::Park {
            imports: vec![("clock_deadline_in", 60_000)],
        }]);
    behaviour.memory_bytes = PAGE as usize;
    let activator = Arc::new(isoplane_harness::fakes::FakeActivator::new(behaviour));
    let module =
        isoplane_sandbox::wasm_sandbox::testing::InstanceSource::module(&*activator).clone();
    let mut manifest = execution::manifest(&module.app);
    manifest.guest_memory_bytes = Some(GuestMemoryBytes::new(PAGE).expect("one page"));
    executor
        .register_module("tenant", activator, manifest)
        .expect("application registers");
    let submit = || {
        let request = isoplane_contracts::guest::HttpRequest {
            method: "GET".into(),
            url: "http://app.example/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        };
        executor
            .submit(
                &module,
                RequestRoute::Handler { route: "/".into() },
                executor.http_record(&module, request),
            )
            .expect("the executor admits the dispatch")
    };
    let _first = submit();
    assert!(
        wait_for(
            || executor
                .resident_ids()
                .into_iter()
                .any(|id| executor.slot(id).is_some_and(|slot| slot.parks() > 0)),
            Duration::from_secs(30)
        ),
        "the first request never parked"
    );
    let _second = submit();
    assert!(
        wait_for(
            || executor.metrics().served_activated >= 2,
            Duration::from_secs(30)
        ),
        "the second dispatch never got an instance"
    );
    assert_eq!(
        executor.metrics().served_shared,
        0,
        "an instance at its soft limit takes no additional dispatches"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_template_at_its_limit_gets_one_start_and_never_enters_the_idle_pool() {
    dispatch_growth(Some(PAGE), 2 * PAGE, 0, 1, 1);
}

#[test]
fn growth_to_exactly_the_limit_prevents_warm_reuse() {
    dispatch_growth(Some(2 * PAGE), 4 * PAGE, 1, 1, 1);
}
