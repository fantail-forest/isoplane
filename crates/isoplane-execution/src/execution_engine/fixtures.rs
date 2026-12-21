//! Inputs shared by tests of admission, placement, scheduling and settlement.
use super::{ExecutionConfig, ExecutionEngine};
pub(super) use crate::fakes::manifest;
use crate::fakes::{FakeActivator, FakeBehaviour};
use isoplane_contracts::identity::DispatchId;
use isoplane_contracts::streams::HttpHead;
use isoplane_contracts::{
    guest::invocation::{DispatchKind, GuestDispatch},
    identity::Revision,
};
use isoplane_sandbox::wasm_sandbox::{testing::InstanceSource, OperationServices};
use std::sync::Arc;

pub(super) fn services() -> Arc<OperationServices> {
    crate::fakes::scripted_services(Vec::new(), 64).0
}

pub(super) fn head() -> HttpHead {
    HttpHead {
        method: "GET".into(),
        uri: "http://app.example/go".into(),
        path: "/go".into(),
        query: vec![],
        headers: vec![],
    }
}

pub(super) fn http(id: u64) -> GuestDispatch {
    GuestDispatch {
        dispatch_id: DispatchId::from_number(id),
        kind: DispatchKind::Http(head().into()),
        cancel_future: isoplane_contracts::identity::OperationId::NONE,
        occupancy_budget_ms: 1_000,
        pending_futures_limit: 64,
        now_ms: 0,
    }
}

pub(super) fn app(
    executor: &Arc<ExecutionEngine>,
    name: &str,
    behaviour: FakeBehaviour,
) -> Revision {
    let act = Arc::new(FakeActivator::named(Revision::new(name, "v1"), behaviour));
    let module = act.module().clone();
    executor
        .register_module("acme", act, manifest(name))
        .expect("register");
    module
}

pub(super) fn executor(cfg: ExecutionConfig) -> Arc<ExecutionEngine> {
    ExecutionEngine::new(cfg, services()).expect("an executor starts")
}
