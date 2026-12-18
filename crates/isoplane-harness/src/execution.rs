//! Execution fixtures shared across integration binaries. Each call binds
//! new services and an isolated worker pool to the requested configuration.
use isoplane_contracts::guest::invocation::{DispatchRecord, HttpRequest};
use isoplane_contracts::identity::Revision;
use std::sync::Arc;

pub use crate::fakes::manifest;
use crate::fakes::FakeFetcher;
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine};
use isoplane_sandbox::wasm_sandbox::OperationServices;

/// An executor with a controlled fetcher and an egress resolver fixed to `addr`.
pub fn start_resolving(
    cfg: ExecutionConfig,
    addr: &str,
) -> (Arc<ExecutionEngine>, Arc<FakeFetcher>) {
    crate::logging::LogCapture::global();
    let (svc, fetcher) = services_resolving(addr);
    let executor = ExecutionEngine::new(cfg, svc).expect("an executor starts");
    (executor, fetcher)
}

pub fn services_resolving(addr: &str) -> (Arc<OperationServices>, Arc<FakeFetcher>) {
    crate::fakes::scripted_services(vec![addr.parse().expect("a literal address")], 1024)
}

pub fn start(cfg: ExecutionConfig) -> Arc<ExecutionEngine> {
    start_resolving(cfg, "93.184.216.34:80").0
}

pub fn http(executor: &ExecutionEngine, module: &Revision, path: &str) -> DispatchRecord {
    executor.http_record(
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
