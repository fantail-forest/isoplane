use std::sync::Arc;

use isoplane_contracts::config::{AppManifest, Bindings};

use isoplane_harness::fakes::FakeFetcher;
use isoplane_host::cell::{Cell, CellConfig, Services};
use isoplane_sandbox::wasm_sandbox::network::OutboundConnections;
use isoplane_sandbox::wasm_sandbox::network::Resolver;

pub struct Fixed(pub Vec<std::net::SocketAddr>);
#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn resolve(
        &self,
        _h: &str,
        _p: u16,
    ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::network::DnsError> {
        Ok(self.0.clone())
    }
}

/// A cell with a controlled fetcher and an egress resolver fixed to `addr`.
#[allow(
    dead_code,
    reason = "Integration test binaries share helpers and use different entry points"
)]
pub fn rig_resolving(cfg: CellConfig, addr: &str) -> (Arc<Cell>, Arc<FakeFetcher>) {
    isoplane_harness::logging::LogCapture::global();
    let (svc, fetcher) = services_resolving(addr);
    let cell = Cell::new(cfg, svc).expect("a cell starts");
    (cell, fetcher)
}

pub fn services_resolving(addr: &str) -> (Arc<Services>, Arc<FakeFetcher>) {
    let fetcher = Arc::new(FakeFetcher::default());
    let egress = Arc::new(OutboundConnections::new(
        Box::new(Fixed(vec![addr.parse().expect("a literal address")])),
        isoplane_harness::uniform_connection_limits(1024),
    ));
    let svc = Arc::new(Services {
        egress,
        fetcher: fetcher.clone(),
    });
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
