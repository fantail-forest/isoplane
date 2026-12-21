use isoplane_sandbox::wasm_sandbox::DnsError;
use isoplane_sandbox::wasm_sandbox::Resolver;

/// A resolver a test with no name to resolve gives the reactor: reaching it
/// is the failure.
pub struct NoDns;

#[async_trait::async_trait]
impl Resolver for NoDns {
    async fn resolve(&self, host: &str) -> Result<Vec<std::net::IpAddr>, DnsError> {
        panic!("the guest must not resolve {host}: this behaviour needs no host lookup")
    }
}
