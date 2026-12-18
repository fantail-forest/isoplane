use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::guest::invocation::{DispatchRecord, HttpRequest};

use isoplane_execution::execution_engine::{
    testing::RequestRoute, ExecutionConfig, ExecutionEngine,
};
use isoplane_harness::fakes::*;
use {
    isoplane_contracts::identity::Revision, isoplane_sandbox::wasm_sandbox::testing::InstanceSource,
};

mod common;
use common::manifest;

struct Rig {
    cell: Arc<ExecutionEngine>,
}

fn rig(cfg: ExecutionConfig) -> Rig {
    let (cell, _fetcher) = common::rig_resolving(cfg, "93.184.216.34:80");
    Rig { cell }
}

fn http(cell: &ExecutionEngine, module: &Revision, path: &str) -> DispatchRecord {
    cell.http_record(
        module,
        HttpRequest {
            method: "GET".into(),
            url: format!("http://app.example{path}"),
            path: path.into(),
            query: vec![],
            headers: vec![],
        },
    )
}

const T: Duration = Duration::from_secs(10);

#[tokio::test]
async fn dropping_a_cell_from_an_async_task_cancels_its_reactor_tasks() {
    let r = rig(isoplane_harness::fakes::execution_config("async-drop"));
    let task = r.cell.reactor().spawn(std::future::pending::<()>());
    r.cell.shutdown_blocking();
    tokio::spawn(async move { drop(r) })
        .await
        .expect("dropping a cell in an async task must not panic");
    let error = tokio::time::timeout(T, task)
        .await
        .expect("cell shutdown must not leave reactor tasks running")
        .expect_err("cell shutdown must cancel pending reactor tasks");
    assert!(
        error.is_cancelled(),
        "reactor tasks must be cancelled without panic"
    );
}

/// The fake guest's lazy-init probe reports `0` for a pristine instance and
/// `1` for a previous dispatch's residue.
#[test]
fn a_reused_instance_keeps_its_residue() {
    let r = rig(isoplane_harness::fakes::execution_config("residue"));
    let act = Arc::new(FakeActivator::named(
        Revision::new("reuse-app", "v1"),
        FakeBehaviour::done().with_lazy_init_probe(),
    ));
    let module = act.module().clone();
    r.cell
        .register_module("acme", act, manifest("reuse-app"))
        .unwrap();

    let mut observed = Vec::new();
    for _ in 0..25 {
        let rec = http(&r.cell, &module, "/probe");
        let out = r
            .cell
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
    assert_eq!(r.cell.metrics().dispatches, 25, "every dispatch is counted");
    r.cell.shutdown_blocking();
}

#[test]
fn clones_of_one_template_never_share_entropy() {
    // No idle instances, so dispatches run on new clones of the template; one
    // may also join an instance whose dispatch has answered but not yet ended,
    // so every step draws.
    let r = rig(ExecutionConfig {
        max_idle_per_module: 0,
        ..isoplane_harness::fakes::execution_config("entropy")
    });
    let act = Arc::new(FakeActivator::named(
        Revision::new("rng", "v1"),
        FakeBehaviour::program(vec![Step::Entropy { bytes: 32 }; 50]),
    ));
    let module = act.module().clone();
    r.cell
        .register_module("acme", act.clone(), manifest("rng"))
        .unwrap();

    for _ in 0..50 {
        let rec = http(&r.cell, &module, "/rng");
        r.cell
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
    r.cell.shutdown_blocking();
}
