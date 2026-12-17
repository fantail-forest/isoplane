//! URL syntax belongs to the fetch capability. Socket policy always
//! evaluates the whole DNS answer, including mixed public and private IPs.
use crate::wasm_sandbox::network::{
    DenyReason, DnsError, NetworkError, OutboundConnections, Reach,
};
use std::net::SocketAddr;

/// Parses an HTTP(S) fetch URL, refusing credentials in its authority.
pub(super) fn parse_url(url: &str) -> Result<url::Url, DenyReason> {
    // Empty userinfo is normalized away, but fetch policy refuses it too.
    let has_userinfo = std::cell::Cell::new(false);
    let on_violation = |violation| {
        if violation == url::SyntaxViolation::EmbeddedCredentials {
            has_userinfo.set(true);
        }
    };
    let parsed = url::Url::options()
        .syntax_violation_callback(Some(&on_violation))
        .parse(url)
        .map_err(|error| DenyReason::Malformed(error.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(DenyReason::Scheme(parsed.scheme().to_owned()));
    }
    if has_userinfo.get() {
        return Err(DenyReason::Malformed(
            "userinfo is not permitted in a fetch url".into(),
        ));
    }
    Ok(parsed)
}

pub(super) async fn pin(
    connections: &OutboundConnections,
    parsed: &url::Url,
    reach: Reach<'_>,
) -> Result<SocketAddr, NetworkError> {
    let host = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.to_owned(),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Ipv6(address)) => address.to_string(),
        None => return Err(DenyReason::Malformed("empty host".into()).into()),
    };
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| DenyReason::Malformed("missing port".into()))?;
    let answer = connections.resolve(&host, Some(port), reach).await?;
    answer.into_iter().next().ok_or(DnsError::NoAddress.into())
}

#[cfg(test)]
mod tests;
