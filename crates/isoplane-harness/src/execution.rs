//! Execution fixtures shared across integration binaries. Each call binds
//! new services and an isolated worker pool to the requested configuration.
use isoplane_contracts::guest::invocation::{DispatchRecord, HttpRequest};
use isoplane_contracts::identity::Revision;
use std::sync::Arc;

use isoplane_contracts::config::{AppManifest, Bindings};

use crate::fakes::FakeFetcher;
use isoplane_sandbox::wasm_sandbox::ConnectionSettings;
use isoplane_sandbox::wasm_sandbox::Resolver;
use {
    isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine},
    isoplane_sandbox::wasm_sandbox::OperationServices,
};

struct Fixed(Vec<std::net::SocketAddr>);
#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn resolve(
        &self,
        _h: &str,
        _p: u16,
    ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
        Ok(self.0.clone())
    }
}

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
    let fetcher = Arc::new(FakeFetcher::default());
    let egress = ConnectionSettings::new(
        Box::new(Fixed(vec![addr.parse().expect("a literal address")])),
        crate::uniform_connection_limits(1024),
    );
    let svc = Arc::new(OperationServices::new(egress).with_http(fetcher.clone()));
    (svc, fetcher)
}

pub fn manifest(name: &str) -> AppManifest {
    AppManifest {
        guest_memory_bytes: None,
        resource_limits: Default::default(),
        validation_limits: Default::default(),
        name: name.into(),
        bindings: Bindings::default(),
    }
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
