use std::net::SocketAddr;
use tokio::net::TcpStream;

use super::{ConnectionOwner, Connector};

/// Native TCP for a host using the current network environment.
#[derive(Default)]
pub struct TcpConnector;

#[async_trait::async_trait]
impl Connector for TcpConnector {
    async fn connect(
        &self,
        owner: &ConnectionOwner,
        destination: SocketAddr,
    ) -> std::io::Result<TcpStream> {
        tracing::debug!(tenant = owner.tenant(), instance = %owner.instance(), %destination, "opening local outbound connection");
        TcpStream::connect(canonical_destination(destination)?).await
    }
}

pub(super) fn canonical_destination(address: SocketAddr) -> std::io::Result<SocketAddr> {
    if let SocketAddr::V6(ipv6) = address {
        if let Some(ipv4) = ipv6.ip().to_ipv4_mapped() {
            if ipv6.scope_id() != 0 || ipv6.flowinfo() != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "an IPv4-mapped destination cannot carry IPv6 scope or flow information",
                ));
            }
            return Ok(SocketAddr::new(ipv4.into(), ipv6.port()));
        }
    }
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::super::NetworkError;
    use super::*;

    struct OwnedPeer(SocketAddr);

    impl crate::wasm_sandbox::network::DestinationPolicy for OwnedPeer {
        fn authorize(
            &self,
            address: SocketAddr,
        ) -> Result<(), crate::wasm_sandbox::network::DenyReason> {
            if address.ip().to_canonical() == self.0.ip().to_canonical()
                && address.port() == self.0.port()
            {
                Ok(())
            } else {
                Err(crate::wasm_sandbox::network::DenyReason::NotAllowlisted(
                    address.to_string(),
                ))
            }
        }
    }

    async fn ipv4_round_trip(mapped: bool, hostname: bool) {
        use crate::wasm_sandbox::network::{ConnectionSettings, Resolver, SystemResolver};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let resolved = if hostname {
            SystemResolver::new()
                .unwrap()
                .resolve("localhost")
                .await
                .unwrap()
                .into_iter()
                .find(|address| address.is_ipv4())
                .map(|address_ip| SocketAddr::new(address_ip, address.port()))
                .expect("localhost must identify its IPv4 loopback peer")
        } else {
            address
        };
        let destination = if mapped {
            let std::net::IpAddr::V4(ip) = resolved.ip() else {
                panic!("the fixture selected an IPv4 peer")
            };
            SocketAddr::new(ip.to_ipv6_mapped().into(), resolved.port())
        } else {
            resolved
        };
        let policy = ConnectionSettings::system(
            crate::wasm_sandbox::network::ConnectionLimits::uniform(1).expect("connection limits"),
        )
        .unwrap()
        .with_destinations(std::sync::Arc::new(OwnedPeer(address)))
        .bind();
        let owner = ConnectionOwner::new(
            "ipv4-qualification".into(),
            isoplane_contracts::identity::InstanceId::fixture(1),
        )
        .unwrap();
        let mut stream = policy.dial(&owner, destination).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        stream.write_all(b"ipv4").await.unwrap();
        let mut received = [0; 4];
        peer.read_exact(&mut received).await.unwrap();
        assert_eq!(
            received, *b"ipv4",
            "the checked provider must deliver bytes to the owned IPv4 peer"
        );
        assert!(
            stream.peer_addr().unwrap().is_ipv4(),
            "an IPv4 destination must use native IPv4 without requiring IPv6 support"
        );
    }

    #[tokio::test]
    async fn a_numeric_ipv4_peer_uses_native_ipv4() {
        ipv4_round_trip(false, false).await;
    }

    #[tokio::test]
    async fn a_mapped_numeric_ipv4_peer_does_not_require_ipv6() {
        ipv4_round_trip(true, false).await;
    }

    #[tokio::test]
    async fn a_mapped_hostname_ipv4_peer_does_not_require_ipv6() {
        ipv4_round_trip(true, true).await;
    }

    #[tokio::test]
    async fn an_owners_exception_admits_exactly_its_private_peer() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let peer = listener.local_addr().unwrap();
        let policy = crate::wasm_sandbox::network::ConnectionSettings::system(
            crate::wasm_sandbox::network::ConnectionLimits::uniform(2).expect("connection limits"),
        )
        .unwrap()
        .bind();
        let stranger = ConnectionOwner::new(
            "stranger".into(),
            isoplane_contracts::identity::InstanceId::fixture(1),
        )
        .unwrap();
        assert!(
            matches!(
                policy.dial(&stranger, peer).await,
                Err(NetworkError::Denied(_))
            ),
            "the public policy must refuse a loopback peer to an owner without an exception"
        );
        let excepted = ConnectionOwner::new(
            "excepted".into(),
            isoplane_contracts::identity::InstanceId::fixture(2),
        )
        .unwrap()
        .with_exceptions(std::sync::Arc::new([peer]));
        assert!(
            policy.dial(&excepted, peer).await.is_ok(),
            "an owner's exception must admit its exact peer"
        );
        let neighbour = SocketAddr::new(peer.ip(), peer.port().wrapping_add(1));
        assert!(
            matches!(
                policy.dial(&excepted, neighbour).await,
                Err(NetworkError::Denied(_))
            ),
            "an exception must not admit another port on the same address"
        );
    }

    #[test]
    fn native_ipv6_destination_metadata_is_preserved() {
        let address = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::7".parse().unwrap(),
            443,
            17,
            4,
        ));
        assert_eq!(
            canonical_destination(address).unwrap(),
            address,
            "native IPv6 must retain its scope, flow information, address and port"
        );
    }

    #[test]
    fn mapped_ipv4_scope_and_flow_information_are_refused() {
        for (flow, scope) in [(1, 0), (0, 1)] {
            let address = SocketAddr::V6(std::net::SocketAddrV6::new(
                std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
                443,
                flow,
                scope,
            ));
            let error =
                canonical_destination(address).expect_err("IPv4 cannot preserve IPv6 metadata");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidInput,
                "mapped metadata must not be silently discarded"
            );
        }
    }

    #[test]
    fn a_connection_cannot_default_an_absent_tenant_identity() {
        let error = ConnectionOwner::new(
            String::new(),
            isoplane_contracts::identity::InstanceId::fixture(1),
        )
        .expect_err("an unidentified connection must be refused");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "the factory must receive an established tenant instead of an anonymous default"
        );
    }
}
