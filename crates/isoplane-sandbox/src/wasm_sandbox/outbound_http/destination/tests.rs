use super::*;
use crate::wasm_sandbox::network::{
    testing::*, ConnectionOwner, DnsError, NetworkError, OutboundConnections, Reach, Resolver,
};
use parking_lot::Mutex;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

async fn check_url(
    service: &OutboundConnections,
    url: &str,
    reach: Reach<'_>,
) -> Result<SocketAddr, NetworkError> {
    let owner = ConnectionOwner::new("fetch".into(), isoplane_contracts::identity::InstanceId(1))?
        .with_exceptions(reach.exceptions.into());
    let target = service
        .pin(owner, endpoint(&parse_url(url)?)?, reach.allowlist)
        .await?;
    Ok(target.address())
}

/// Answers differently on each call, the shape of a DNS rebinding attack.
struct Rebinder {
    answers: Mutex<Vec<Vec<IpAddr>>>,
    calls: Arc<AtomicU64>,
}
impl Rebinder {
    fn new(answers: Vec<Vec<IpAddr>>) -> Self {
        Self {
            answers: Mutex::new(answers),
            calls: Arc::new(AtomicU64::new(0)),
        }
    }
}
#[async_trait::async_trait]
impl Resolver for Rebinder {
    async fn resolve(
        &self,
        _host: &str,
    ) -> Result<Vec<std::net::IpAddr>, crate::wasm_sandbox::network::DnsError> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed) as usize;
        let a = self.answers.lock();
        Ok(a.get(n).or_else(|| a.last()).cloned().unwrap_or_default())
    }
}

#[tokio::test]
async fn private_and_link_local_are_denied() {
    for ip in [
        [10, 0, 0, 1],
        [172, 16, 5, 5],
        [192, 168, 1, 1],
        [127, 0, 0, 1],
        [169, 254, 169, 254],
        [100, 64, 0, 1],
        [0, 0, 0, 0],
    ] {
        let p = policy(Fixed(vec![IpAddr::from(ip)]));
        let err = check_url(&p, "http://target.example/", Reach::default())
            .await
            .expect_err("a private address must be refused");
        assert!(
            matches!(
                err,
                NetworkError::Denied(DenyReason::AddressDeniedByPolicy(_))
            ),
            "{ip:?} was not denied: {err}"
        );
    }
    let p = policy(Fixed(vec![IpAddr::from([93, 184, 216, 34])]));
    assert!(
        check_url(&p, "http://example.com/", Reach::default())
            .await
            .is_ok(),
        "a public address is dialable"
    );
}

#[tokio::test]
async fn ipv6_loopback_ula_and_v4_mapped_are_denied() {
    for lit in ["[::1]", "[fc00::1]", "[fe80::1]", "[::ffff:127.0.0.1]"] {
        let ip: IpAddr = lit.trim_matches(['[', ']']).parse().expect("literal");
        let p = policy(Fixed(vec![ip]));
        let err = check_url(&p, &format!("http://{lit}/"), Reach::default())
            .await
            .expect_err("a private v6 address must be refused");
        assert!(
            matches!(
                err,
                NetworkError::Denied(DenyReason::AddressDeniedByPolicy(_))
            ),
            "{lit} allowed: {err}"
        );
    }
}

#[tokio::test]
async fn dns_rebinding_cannot_move_the_target_after_the_check() {
    let rebinder = Rebinder::new(vec![
        vec![IpAddr::from([93, 184, 216, 34])],
        vec![IpAddr::from([127, 0, 0, 1])],
    ]);
    let resolutions = rebinder.calls.clone();
    let p = policy(rebinder);
    let pinned = check_url(&p, "https://rebind.example/", Reach::default())
        .await
        .expect("the first answer is public");
    assert_eq!(
        pinned,
        SocketAddr::from(([93, 184, 216, 34], 443)),
        "the pinned address is the one that was checked"
    );
    assert_eq!(
        resolutions.load(Ordering::Relaxed),
        1,
        "the policy must resolve exactly once"
    );
    assert_ne!(
        pinned.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "the second DNS answer has nothing left to move"
    );
}

#[tokio::test]
async fn a_mixed_answer_is_denied_entirely() {
    let p = policy(Fixed(vec![
        IpAddr::from([93, 184, 216, 34]),
        IpAddr::from([192, 168, 0, 5]),
    ]));
    let err = check_url(&p, "http://mixed.example/", Reach::default())
        .await
        .expect_err("an answer with a private address must be refused");
    assert!(
        matches!(err, NetworkError::Denied(DenyReason::AddressDeniedByPolicy(ip)) if ip == IpAddr::V4(Ipv4Addr::new(192, 168, 0, 5))),
        "the answer is refused outright, not narrowed to the public address"
    );
}

#[tokio::test]
async fn only_http_and_https_egress_exists() {
    let p = policy(Fixed(vec![IpAddr::from([93, 184, 216, 34])]));
    for url in ["file:///etc/passwd", "gopher://x/", "ftp://x/"] {
        assert!(
            matches!(
                check_url(&p, url, Reach::default()).await,
                Err(NetworkError::Denied(DenyReason::Scheme(_)))
            ),
            "{url} is not dialable"
        );
    }
    assert!(
        matches!(
            check_url(&p, "http://user:pw@example.com/", Reach::default()).await,
            Err(NetworkError::Denied(DenyReason::Malformed(_)))
        ),
        "userinfo in the authority is refused"
    );
}

#[tokio::test]
async fn malformed_authorities_and_credentials_are_refused_before_dns() {
    let calls = Arc::new(AtomicU64::new(0));
    let policy = policy(CountingFailure(calls.clone()));
    for url in [
        "http://[::1]junk:1234/",
        "http://[::1]junk/",
        "http://[not-an-ip]:1234/",
        "http://[::1/",
        "http://example.com:65536/",
        "http://user:password@example.com/",
        "http://user@example.com/",
        "http://@example.com/",
        "http://:@example.com/",
    ] {
        let result = check_url(&policy, url, Reach::default()).await;
        assert!(
            matches!(result, Err(NetworkError::Denied(DenyReason::Malformed(_)))),
            "{url} must be refused as malformed before DNS: {result:?}"
        );
    }
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "invalid URLs must never reach DNS"
    );
}

#[tokio::test]
async fn normalized_url_hosts_and_ports_reach_the_allowlist_and_resolver() {
    struct RecordingResolver(Arc<Mutex<Vec<String>>>);

    #[async_trait::async_trait]
    impl Resolver for RecordingResolver {
        async fn resolve(&self, host: &str) -> Result<Vec<std::net::IpAddr>, DnsError> {
            self.0.lock().push(host.to_owned());
            Ok(vec![IpAddr::from([8, 8, 8, 8])])
        }
    }

    let queries = Arc::new(Mutex::new(Vec::new()));
    let policy = policy(RecordingResolver(queries.clone()));
    let mut expected = Vec::new();
    for (url, host, port) in [
        ("https://EXAMPLE.com/", "example.com", 443),
        ("http://EXAMPLE.com:8181/", "example.com", 8181),
        (
            "http://[2001:4860:4860::8888]:8080/",
            "2001:4860:4860::8888",
            8080,
        ),
        ("http://0x08080808/", "8.8.8.8", 80),
    ] {
        let target = check_url(&policy, url, only(&[host.to_owned()]))
            .await
            .expect("the normalized host is allowlisted");
        if let Ok(ip) = host.parse::<IpAddr>() {
            assert_eq!(
                target,
                SocketAddr::new(ip, port),
                "numeric destinations retain the normalized address and port"
            );
        } else {
            assert_eq!(
                target,
                SocketAddr::from(([8, 8, 8, 8], port)),
                "the URL's port must be pinned"
            );
            expected.push(host.to_owned());
        }
    }
    assert_eq!(
        *queries.lock(),
        expected,
        "only normalized domain names reach the resolver"
    );
}

#[tokio::test]
async fn allowlist_supports_exact_and_wildcard_hosts() {
    let p = policy(Fixed(vec![IpAddr::from([93, 184, 216, 34])]));
    let list = vec!["api.example.com".to_string(), "*.cdn.example".to_string()];
    assert!(
        check_url(&p, "https://api.example.com/x", only(&list))
            .await
            .is_ok(),
        "an exact entry matches"
    );
    assert!(
        check_url(&p, "https://a.cdn.example/x", only(&list))
            .await
            .is_ok(),
        "a wildcard matches a subdomain"
    );
    assert!(
        check_url(&p, "https://cdn.example/x", only(&list))
            .await
            .is_ok(),
        "a wildcard matches its bare suffix"
    );
    let err = check_url(&p, "https://evil.example/x", only(&list))
        .await
        .expect_err("a host off the list is refused");
    assert!(
        matches!(err, NetworkError::Denied(DenyReason::NotAllowlisted(ref host)) if host == "evil.example"),
        "the refusal names the host"
    );
    assert!(
        check_url(&p, "https://notcdn.example/x", only(&list))
            .await
            .is_err(),
        "`*.cdn.example` is not a raw suffix match"
    );
}

#[test]
fn urls_parse_the_way_the_policy_assumes() {
    let parsed = parse_url("https://example.com/a?b=c").expect("parses");
    assert_eq!(parsed.scheme(), "https");
    assert_eq!(parsed.host_str(), Some("example.com"));
    assert_eq!(parsed.port_or_known_default(), Some(443));
    assert_eq!(
        &parsed[url::Position::BeforePath..url::Position::AfterQuery],
        "/a?b=c"
    );
    assert_eq!(
        parse_url("http://example.com:8080").expect("parses").port(),
        Some(8080),
        "an explicit port is kept"
    );
    assert_eq!(
        parse_url("http://[::1]:9/").expect("parses").host(),
        Some(url::Host::Ipv6(Ipv6Addr::LOCALHOST)),
        "an IPv6 host remains an address rather than its bracketed serialization"
    );
    assert_eq!(
        parse_url("http://EXAMPLE.com/").expect("parses").host_str(),
        Some("example.com"),
        "hosts are lower-cased"
    );
}
