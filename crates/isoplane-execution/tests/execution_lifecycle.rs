use isoplane_harness::execution;
use std::sync::Arc;
use std::time::Duration;

use isoplane_execution::execution_engine::{testing::RequestRoute, ExecutionConfig};
use isoplane_harness::fakes::*;
use {
    isoplane_contracts::identity::Revision, isoplane_sandbox::wasm_sandbox::testing::InstanceSource,
};

use isoplane_harness::execution::{http, manifest};

const T: Duration = Duration::from_secs(10);

#[tokio::test]
async fn dropping_an_executor_from_an_async_task_cancels_its_reactor_tasks() {
    let executor = execution::start(isoplane_harness::fakes::execution_config("async-drop"));
    let task = executor.reactor().spawn(std::future::pending::<()>());
    executor.shutdown_blocking();
    tokio::spawn(async move { drop(executor) })
        .await
        .expect("dropping an executor in an async task must not panic");
    let error = tokio::time::timeout(T, task)
        .await
        .expect("executor shutdown must not leave reactor tasks running")
        .expect_err("executor shutdown must cancel pending reactor tasks");
    assert!(
        error.is_cancelled(),
        "reactor tasks must be cancelled without panic"
    );
}

/// The fake guest's lazy-init probe reports `0` for a pristine instance and
/// `1` for a previous dispatch's residue.
#[test]
fn a_reused_instance_keeps_its_residue() {
    let executor = execution::start(isoplane_harness::fakes::execution_config("residue"));
    let act = Arc::new(FakeActivator::named(
        Revision::new("reuse-app", "v1"),
        FakeBehaviour::done().with_lazy_init_probe(),
    ));
    let module = act.module().clone();
    executor
        .register_module("acme", act, manifest("reuse-app"))
        .unwrap();

    let mut observed = Vec::new();
    for _ in 0..25 {
        let rec = http(&executor, &module, "/probe");
        let out = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler {
                    route: "/probe".into(),
                },
                rec,
                T,
            )
            .unwrap();
        assert_eq!(out.status, 200, "reuse-app failed: {:?}", out.trap);
        observed.push(out.body[0]);
    }

    assert_eq!(observed[0], 0, "the first dispatch cannot observe residue");
    assert!(
        observed[1..].contains(&1),
        "reuse must let per-instance memoization pay off: {observed:?}"
    );
    assert_eq!(
        executor.metrics().dispatches,
        25,
        "every dispatch is counted"
    );
    executor.shutdown_blocking();
}

#[test]
fn clones_of_one_template_never_share_entropy() {
    // No idle instances, so dispatches run on new clones of the template; one
    // may also join an instance whose dispatch has answered but not yet ended,
    // so every step draws.
    let executor = execution::start(ExecutionConfig {
        max_idle_per_generation: 0,
        ..isoplane_harness::fakes::execution_config("entropy")
    });
    let act = Arc::new(FakeActivator::named(
        Revision::new("rng", "v1"),
        FakeBehaviour::program(vec![Step::Entropy { bytes: 32 }; 50]),
    ));
    let module = act.module().clone();
    executor
        .register_module("acme", act.clone(), manifest("rng"))
        .unwrap();

    for _ in 0..50 {
        let rec = http(&executor, &module, "/rng");
        executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler {
                    route: "/rng".into(),
                },
                rec,
                T,
            )
            .unwrap();
    }
    let draws = act.entropy.lock().clone();
    assert_eq!(draws.len(), 50, "every dispatch drew entropy");
    let unique: std::collections::HashSet<Vec<u8>> = draws.into_iter().collect();
    assert_eq!(
        unique.len(),
        50,
        "clones of one template shared an RNG stream"
    );
    assert!(
        unique.iter().all(|d| d.iter().any(|b| *b != 0)),
        "entropy was zero-filled"
    );
    executor.shutdown_blocking();
}
