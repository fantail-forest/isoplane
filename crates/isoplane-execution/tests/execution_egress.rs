use std::sync::Arc;
use std::time::Duration;

use isoplane_test_support::wait_for;

use isoplane_contracts::guest::invocation::{DispatchRecord, HttpRequest};
use isoplane_contracts::guest::result::{FutureError, ResultRecord};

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
    fetcher: Arc<FakeFetcher>,
}

fn rig_resolving(cfg: ExecutionConfig, addr: &str) -> Rig {
    let (cell, fetcher) = common::rig_resolving(cfg, addr);
    Rig { cell, fetcher }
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

#[test]
fn a_guest_cannot_fetch_a_private_address() {
    let r = rig_resolving(
        isoplane_harness::fakes::execution_config("ssrf"),
        "169.254.169.254:80",
    );
    let act = Arc::new(FakeActivator::named(
        Revision::new("prober", "v1"),
        FakeBehaviour::program([Step::Fetch {
            url: "http://169.254.169.254/latest/meta-data/".into(),
            times: 1,
        }]),
    ));
    let module = act.module().clone();
    r.cell
        .register_module("acme", act.clone(), manifest("prober"))
        .unwrap();

    let rx = r
        .cell
        .submit(
            &module,
            RequestRoute::Handler {
                route: "/probe".into(),
            },
            http(&r.cell, &module, "/probe"),
        )
        .unwrap();
    assert!(
        wait_for(|| !act.wakes().is_empty(), Duration::from_secs(5)),
        "the guest was never told what happened to its fetch"
    );
    let res = act.wakes()[0].result.clone();
    match res {
        ResultRecord::Err(FutureError::Denied(m)) => {
            assert!(m.contains("169.254.169.254"), "{m}");
        }
        other => panic!("the metadata endpoint was reachable: {other:?}"),
    }
    assert!(
        r.fetcher.connected_to.lock().is_empty(),
        "the host dialled a link-local address"
    );
    drop(rx);
    r.cell.shutdown_blocking();
}

#[test]
fn an_endpoint_exception_lets_only_its_own_application_reach_a_private_peer() {
    let r = rig_resolving(
        isoplane_harness::fakes::execution_config("exceptions"),
        "10.0.0.5:80",
    );
    let fetching = |name: &str| {
        Arc::new(FakeActivator::named(
            Revision::new(name, "v1"),
            FakeBehaviour::program([Step::Fetch {
                url: "http://10.0.0.5/".into(),
                times: 1,
            }]),
        ))
    };
    let excepted = fetching("database-client");
    let other = fetching("neighbour");
    r.cell
        .register_with_grant(
            "acme",
            excepted.clone(),
            manifest("database-client"),
            isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
                "acme",
                excepted.module().clone(),
                Default::default(),
                vec!["10.0.0.5:80".parse().expect("endpoint")],
            )
            .unwrap()
            .authorize("acme", excepted.module())
            .unwrap(),
        )
        .unwrap();
    r.cell
        .register_module("acme", other.clone(), manifest("neighbour"))
        .unwrap();
    let mut pending = Vec::new();
    for act in [&excepted, &other] {
        let module = act.module().clone();
        pending.push(
            r.cell
                .submit(
                    &module,
                    RequestRoute::Handler {
                        route: "/query".into(),
                    },
                    http(&r.cell, &module, "/query"),
                )
                .unwrap(),
        );
        assert!(
            wait_for(|| !act.wakes().is_empty(), Duration::from_secs(5)),
            "the guest was never told what happened to its fetch"
        );
    }
    assert!(
        !matches!(
            excepted.wakes()[0].result,
            ResultRecord::Err(FutureError::Denied(_))
        ),
        "the application granted the exception must reach its private peer: {:?}",
        excepted.wakes()[0].result
    );
    assert!(
        matches!(
            other.wakes()[0].result,
            ResultRecord::Err(FutureError::Denied(_))
        ),
        "another application on the same cell must not inherit the exception: {:?}",
        other.wakes()[0].result
    );
    drop(pending);
    r.cell.shutdown_blocking();
}
