use super::*;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};

pub(in crate::wasm_sandbox) struct Fixed(pub(in crate::wasm_sandbox) Vec<SocketAddr>);
#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn resolve(
        &self,
        _h: &str,
        _p: u16,
    ) -> Result<Vec<SocketAddr>, crate::wasm_sandbox::network::DnsError> {
        Ok(self.0.clone())
    }
}

pub(in crate::wasm_sandbox) fn sa(ip: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
}

/// A reach restricted to `list`, with no exceptions.
pub(in crate::wasm_sandbox) fn only(list: &[String]) -> Reach<'_> {
    Reach {
        allowlist: Some(list),
        exceptions: &[],
    }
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
    async fn resolve(&self, host: &str, _: u16) -> Result<Vec<SocketAddr>, DnsError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(DnsError::Lookup {
            host: host.to_owned(),
            kind: isoplane_contracts::guest::native_io::DnsFailure::Temporary,
            message: "DNS server returned SERVFAIL".into(),
        })
    }
}
