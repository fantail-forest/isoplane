use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use ipnet::{IpNet, Ipv6Net};
use rune_ip::Category;
use serde::{Deserialize, Serialize};

use super::{DenyReason, DestinationPolicy};

/// Public outbound destinations shared by preparation and execution.
/// Exact operator-approved application endpoints can supplement this policy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PublicDestinations {
    /// Additional IPv4 and IPv6 CIDRs excluded from public egress.
    deny_ranges: Vec<IpNet>,
    /// This node's RFC 6052 translator, when translated public IPv4 egress is required.
    nat64_prefix: Option<Nat64Prefix>,
}

impl PublicDestinations {
    fn allows(&self, ip: IpAddr) -> bool {
        if self.deny_ranges.iter().any(|range| range.contains(&ip)) {
            return false;
        }
        let canonical = rune_ip::canonical(ip);
        if canonical != ip {
            return self.allows(canonical);
        }
        let category = rune_ip::category(ip);
        if let (Some(prefix), IpAddr::V6(v6)) = (self.nat64_prefix, ip) {
            if prefix.0.contains(&v6) {
                return matches!(
                    category,
                    Category::Global | Category::Translation | Category::UniqueLocal
                ) && prefix.extract(v6).is_some_and(|v4| self.allows(v4.into()));
            }
        }
        matches!(category, Category::Global | Category::Anycast)
            && ip != IpAddr::V4(Ipv4Addr::new(168, 63, 129, 16)) // Azure WireServer
    }
}

impl DestinationPolicy for PublicDestinations {
    fn authorize(&self, address: SocketAddr) -> Result<(), DenyReason> {
        if self.allows(address.ip()) {
            Ok(())
        } else {
            Err(DenyReason::AddressDeniedByPolicy(address.ip()))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "Ipv6Net")]
struct Nat64Prefix(Ipv6Net);

impl TryFrom<Ipv6Net> for Nat64Prefix {
    type Error = &'static str;

    fn try_from(net: Ipv6Net) -> Result<Self, Self::Error> {
        if !matches!(net.prefix_len(), 32 | 40 | 48 | 56 | 64 | 96)
            || net.addr() != net.network()
            || net.addr().octets()[8] != 0
        {
            return Err("nat64_prefix requires an aligned RFC 6052 /32, /40, /48, /56, /64 or /96 network with a zero reserved octet");
        }
        Ok(Self(net))
    }
}

impl Nat64Prefix {
    fn extract(self, address: Ipv6Addr) -> Option<Ipv4Addr> {
        let bytes = address.octets();
        let start = usize::from(self.0.prefix_len() / 8);
        if start == 12 {
            return Some(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]));
        }
        // RFC 6052 splits the embedded address around the reserved octet at offset 8.
        let before = 8 - start;
        let end = 9 + (4 - before);
        if bytes[8] != 0 || bytes[end..].iter().any(|&byte| byte != 0) {
            return None;
        }
        let mut ipv4 = [0; 4];
        ipv4[..before].copy_from_slice(&bytes[start..8]);
        ipv4[before..].copy_from_slice(&bytes[9..end]);
        Some(Ipv4Addr::from(ipv4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_rules_apply_to_both_the_presented_and_underlying_address() {
        let policy: PublicDestinations = serde_json::from_str(
            r#"{
            "deny_ranges": ["8.8.8.0/24", "64:ff9b::909:900/120"],
            "nat64_prefix": "64:ff9b::/96"
        }"#,
        )
        .unwrap();
        for (ip, allowed) in [
            ("8.8.8.1", false),
            ("::ffff:8.8.8.1", false),
            ("::8.8.8.1", false),
            ("64:ff9b::808:801", false),
            ("64:ff9b::909:901", false),
            ("64:ff9b::1", false),
            ("64:ff9b::101:101", true),
            ("192.0.0.9", true),
            ("192.0.0.10", true),
            ("2001:4860:4860::8888", true),
            ("2002:0101:0101::", false),
            ("2001::1", false),
        ] {
            let ip = ip.parse::<IpAddr>().unwrap();
            assert_eq!(policy.authorize_resolution(ip).is_ok(), allowed, "{ip}");
            assert_eq!(
                policy.authorize(SocketAddr::new(ip, 443)).is_ok(),
                allowed,
                "{ip}"
            );
        }
    }

    #[test]
    fn each_supported_nat64_layout_decodes_the_same_ipv4_peer() {
        for (prefix, ip) in [
            ("fd00:1::/32", "fd00:1:c000:201::"),
            ("fd00:1::/40", "fd00:1:c0:2:1::"),
            ("fd00:1::/48", "fd00:1:0:c000:2:100::"),
            ("fd00:1::/56", "fd00:1:0:c0:0:201::"),
            ("fd00:1::/64", "fd00:1:0:0:c0:2:100:0"),
            ("fd00:1::/96", "fd00:1::c000:201"),
        ] {
            let prefix = Nat64Prefix::try_from(prefix.parse::<Ipv6Net>().unwrap()).unwrap();
            assert_eq!(
                prefix.extract(ip.parse().unwrap()),
                Some(Ipv4Addr::new(192, 0, 2, 1)),
                "{ip}"
            );
        }
    }
}
