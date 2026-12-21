use isoplane_sandbox::wasm_sandbox::DnsError;
use isoplane_sandbox::wasm_sandbox::Resolver;

/// A resolver answering every name with the same addresses.
pub struct FixedDns(pub Vec<std::net::IpAddr>);

#[async_trait::async_trait]
impl Resolver for FixedDns {
    async fn resolve(&self, _: &str) -> Result<Vec<std::net::IpAddr>, DnsError> {
        Ok(self.0.clone())
    }
}
