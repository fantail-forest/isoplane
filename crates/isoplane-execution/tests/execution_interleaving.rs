use isoplane_harness::execution;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::config::LifecycleTier;
use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_execution::execution_engine::{
    testing::{InvocationReply, RequestRoute},
    ExecutionEngine,
};
use isoplane_sandbox::wasm_sandbox::{Completion, WasmSandbox};
use isoplane_test_support::wait_for;
use {
    isoplane_contracts::identity::{InstanceId, Revision},
    isoplane_sandbox::wasm_sandbox::testing::ActivationImage,
};

/// Long enough that a waiting dispatch is still waiting when the test checks.
const WAIT_MS: &str = "30000";

fn rig() -> (Arc<ExecutionEngine>, Revision) {
    let engine = Arc::new(WasmSandbox::new(isoplane_fixtures::engine_config(16)).expect("engine"));
    let module = Revision::new("quotes-api", "v1");
    let activator = engine
        .load_template(&isoplane_fixtures::rust("quotes-api"))
        .map(|template| ActivationImage::new(engine, template, module.clone()))
        .expect("quotes-api.wasm must compile");
    let (executor, _) = execution::start_resolving(
        isoplane_harness::fakes::execution_config("interleaving"),
        "93.184.216.34:80",
    );
    executor
        .register_module(
            "acme",
            Arc::new(activator),
            execution::manifest("quotes-api"),
        )
        .expect("register quotes-api");
    (executor, module)
}

fn request(
    executor: &ExecutionEngine,
    module: &Revision,
    path: &str,
    query: Vec<(String, String)>,
) -> isoplane_contracts::guest::invocation::DispatchRecord {
    executor.http_record(
        module,
        HttpRequest {
            method: "GET".into(),
            url: format!("http://app.example{path}"),
            path: path.into(),
            query,
            headers: vec![],
        },
    )
}

/// Starts a dispatch that waits on a host timer for [`WAIT_MS`].
fn waiting(executor: &ExecutionEngine, module: &Revision) -> Receiver<InvocationReply> {
    let record = request(
        executor,
        module,
        "/park",
        vec![("ms".into(), WAIT_MS.into())],
    );
    executor
        .submit(
            module,
            RequestRoute::Handler {
                route: "/park".into(),
            },
            record,
        )
        .expect("the executor must admit the waiting dispatch")
}

/// Waits, within a deadline that fails a hung test, until `admitted`
/// dispatches have their instances and every resident instance has run a
/// slice and parked.
fn until_parked(executor: &ExecutionEngine, admitted: u64) -> Vec<InstanceId> {
    let mut ids = Vec::new();
    assert!(
        wait_for(
            || {
                let metrics = executor.metrics();
                ids = executor.resident_ids();
                let parked = ids.iter().all(|id| {
                    executor.slot(*id).is_some_and(|slot| {
                        slot.parks() > 0 && slot.state() == LifecycleTier::Parked
                    })
                });
                metrics.served_activated + metrics.served_shared == admitted && parked
            },
            Duration::from_secs(30)
        ),
        "the executor never parked {admitted} dispatches: {ids:?}"
    );
    ids
}

#[test]
fn a_dispatch_joins_an_instance_whose_dispatch_is_waiting_and_finishes_first() {
    let (executor, module) = rig();
    let first = waiting(&executor, &module);
    let instance = until_parked(&executor, 1)[0];

    let record = request(&executor, &module, "/routes", vec![]);
    let second = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler {
                route: "/routes".into(),
            },
            record,
            Duration::from_secs(30),
        )
        .expect("the second dispatch must finish");
    assert_eq!(
        (second.status, second.completion),
        (200, Completion::Done),
        "the second dispatch must succeed: {second:?}"
    );
    assert_eq!(
        second.instance, instance,
        "the second dispatch must run on the instance the first is waiting on"
    );
    assert!(
        matches!(first.try_recv(), Err(TryRecvError::Empty)),
        "the first dispatch must still be waiting when the second finishes"
    );
    assert_eq!(
        executor.metrics().served_shared,
        1,
        "the second dispatch joined, it did not activate"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_full_instance_sends_the_next_dispatch_to_another() {
    let (executor, module) = rig();
    let mut held = Vec::new();
    for admitted in 1..=8 {
        held.push(waiting(&executor, &module));
        until_parked(&executor, admitted);
    }
    held.push(waiting(&executor, &module));
    let instances = until_parked(&executor, 9);
    assert_eq!(
        (instances.len(), executor.metrics().served_shared),
        (2, 7),
        "the ninth dispatch must get a second instance once the first holds eight"
    );
    for dispatch in &held {
        assert!(
            matches!(dispatch.try_recv(), Err(TryRecvError::Empty)),
            "every dispatch must still be waiting"
        );
    }
    executor.shutdown_blocking();
}
