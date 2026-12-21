use super::*;

impl ConnectionSettings {
    pub(in crate::wasm_sandbox) fn bind(self) -> OutboundConnections {
        self.share().scope(Default::default(), None)
    }
}

impl OutboundConnections {
    pub(in crate::wasm_sandbox) fn instance_connections(
        &self,
        instance: isoplane_contracts::identity::InstanceId,
    ) -> u64 {
        self.shared.instance_connections(instance)
    }
}
use std::sync::atomic::{AtomicU64, Ordering};

pub(in crate::wasm_sandbox) struct Fixed(pub(in crate::wasm_sandbox) Vec<IpAddr>);
#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn resolve(
        &self,
        _h: &str,
    ) -> Result<Vec<std::net::IpAddr>, crate::wasm_sandbox::network::DnsError> {
        Ok(self.0.clone())
    }
}

pub(in crate::wasm_sandbox) fn unrestricted() -> ConnectionOwner {
    ConnectionOwner::new(
        "fixture".into(),
        isoplane_contracts::identity::InstanceId::fixture(1),
    )
    .expect("fixture owner")
}

pub(in crate::wasm_sandbox) fn only(list: &[String]) -> ConnectionOwner {
    unrestricted().with_allowlist(Some(list.to_vec().into()))
}

pub(in crate::wasm_sandbox) fn policy(r: impl Resolver) -> OutboundConnections {
    settings(r).bind()
}

pub(super) fn settings(r: impl Resolver) -> ConnectionSettings {
    ConnectionSettings::new(
        Box::new(r),
        crate::wasm_sandbox::network::ConnectionLimits::uniform(100).expect("connection limits"),
    )
}

pub(in crate::wasm_sandbox) struct CountingFailure(pub(in crate::wasm_sandbox) Arc<AtomicU64>);
#[async_trait::async_trait]
impl Resolver for CountingFailure {
    async fn resolve(&self, host: &str) -> Result<Vec<std::net::IpAddr>, DnsError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(DnsError::Lookup {
            host: host.to_owned(),
            kind: isoplane_contracts::guest::native_io::DnsFailure::Temporary,
            message: "DNS server returned SERVFAIL".into(),
        })
    }
}
