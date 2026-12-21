mod attempts;
mod connection;
mod dns;
mod quota;
pub use connection::TcpConnector;
mod error;
use dns::SystemResolver;
pub use error::NetworkError;
pub use quota::{
    ConnectionCeilings, ConnectionLimit, ConnectionLimitProblem, ConnectionLimits,
    ConnectionLimitsError,
};

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use tracing::Instrument;

/// The fetch adapter has already decoded its authority and port.
#[cfg(feature = "rust-guests")]
pub(super) enum Destination {
    Name(String, u16),
    Address(SocketAddr),
}

/// A transport may open the selected numeric peer once. It receives no
/// resolver and cannot change the destination while connecting.
#[cfg(feature = "rust-guests")]
pub struct PinnedConnection {
    attempt: ConnectAttempt,
    peer: SocketAddr,
}

#[cfg(feature = "rust-guests")]
impl PinnedConnection {
    pub fn address(&self) -> SocketAddr {
        self.peer
    }

    pub async fn open(
        self,
    ) -> Result<(tokio::net::TcpStream, impl FnOnce() -> ConnectionPermit), NetworkError> {
        let stream = self.attempt.connect(self.peer).await?;
        Ok((stream, move || self.attempt.established()))
    }
}

pub(super) use super::api::{
    ConnectionOwner, Connector, DenyReason, DestinationPolicy, DnsError, Resolver,
};

/// Host input to a single set of guest services. There are no active
/// sockets, permits or waiters until the sandbox binds these settings.
pub struct ConnectionSettings {
    resolver: Box<dyn Resolver>,
    connector: Arc<dyn Connector>,
    destinations: Arc<dyn DestinationPolicy>,
    limits: ConnectionLimits,
}

impl ConnectionSettings {
    /// Bind new quotas for each disposable store. The selected services must
    /// carry the limits that were part of this preparation's identity.
    pub(super) fn for_preparation(
        policy: &super::PreparationNetwork,
        create: &super::PreparationConnections,
        lifetime: NetworkLifetime,
    ) -> Result<OutboundConnections, super::CaptureError> {
        let limits = policy.connection_limits()?;
        let settings =
            create(&policy.destinations, limits).map_err(super::CaptureError::Resolver)?;
        if settings.limits != limits {
            return Err(super::CaptureError::InvalidRequest(
                "preparation connection limits changed",
            ));
        }
        Ok(settings.share().scope(lifetime, None))
    }

    pub fn new(resolver: Box<dyn Resolver>, limits: ConnectionLimits) -> Self {
        Self {
            resolver,
            connector: Arc::new(TcpConnector),
            destinations: Arc::new(PublicDestinations::default()),
            limits,
        }
    }

    pub fn system(limits: ConnectionLimits) -> Result<Self, DnsError> {
        Ok(Self::new(Box::new(SystemResolver::new()?), limits))
    }

    pub fn with_connector(mut self, connector: Arc<dyn Connector>) -> Self {
        self.connector = connector;
        self
    }

    pub fn with_destinations(mut self, destinations: Arc<dyn DestinationPolicy>) -> Self {
        self.destinations = destinations;
        self
    }

    pub(super) fn share(self) -> Arc<SharedConnections> {
        Arc::new(SharedConnections {
            open: Arc::new(quota::OpenConnections::new(self.limits)),
            pending: Arc::new(attempts::PendingConnections::new(
                self.limits.ceilings().in_progress,
            )),
            settings: self,
        })
    }
}

/// Shared by this installation's dispatches. Preparation binds a fresh
/// instance with its own limits and no serving connections.
pub(super) struct SharedConnections {
    settings: ConnectionSettings,
    open: Arc<quota::OpenConnections>,
    pending: Arc<attempts::PendingConnections>,
}

impl SharedConnections {
    pub(super) fn instance_connections(
        &self,
        instance: isoplane_contracts::identity::InstanceId,
    ) -> u64 {
        self.open.instance(instance)
    }

    pub(super) fn scope(
        self: &Arc<Self>,
        lifetime: NetworkLifetime,
        on_denial: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> OutboundConnections {
        OutboundConnections {
            shared: self.clone(),
            lifetime,
            on_denial,
        }
    }
}

/// One operation's authority, deadline and accounting. Pending work keeps
/// these bindings even when a later dispatch uses the same instance.
#[derive(Clone)]
pub(super) struct OutboundConnections {
    shared: Arc<SharedConnections>,
    lifetime: NetworkLifetime,
    on_denial: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Counts one open connection against its instance until the host socket is released.
pub struct ConnectionPermit {
    open: Arc<quota::OpenConnections>,
    holding: quota::Holding,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.open.release(&self.holding);
    }
}

/// A connection one instance has in progress, holding its open permit.
/// Dropping it releases both and lets the instance's next queued attempt
/// start; ending it once established releases only its place in the queue.
pub struct ConnectAttempt {
    policy: OutboundConnections,
    owner: ConnectionOwner,
    // Before the slot, which drops after it: a failed attempt's permit is
    // returned before the next queued attempt is admitted to take one.
    permit: ConnectionPermit,
    _slot: attempts::Attempt,
}

impl ConnectAttempt {
    #[cfg(feature = "rust-guests")]
    pub fn pin(self, peer: SocketAddr) -> PinnedConnection {
        PinnedConnection {
            attempt: self,
            peer,
        }
    }

    /// Opens host-owned TCP to an authorized destination.
    pub async fn connect(
        &self,
        destination: SocketAddr,
    ) -> Result<tokio::net::TcpStream, NetworkError> {
        self.policy
            .lifetime
            .guard(self.policy.dial(&self.owner, destination))
            .await?
    }

    /// Ends the attempt and returns its open permit, for the host socket to hold.
    pub fn established(self) -> ConnectionPermit {
        self.permit
    }
}

impl OutboundConnections {
    /// Record at the rejecting operation, before its result can be observed
    /// more than once. Resolver failures and malformed URLs never reach here.
    fn refusal(&self, reason: DenyReason) -> DenyReason {
        if let Some(on_denial) = &self.on_denial {
            on_denial();
        }
        reason
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn lifetime(&self) -> &NetworkLifetime {
        &self.lifetime
    }

    /// A normalized DNS name is checked before the resolver sees it.
    async fn lookup(
        &self,
        name: &str,
        owner: &ConnectionOwner,
    ) -> Result<Vec<IpAddr>, NetworkError> {
        if owner
            .allowlist()
            .is_some_and(|list| !list.contains_name(name))
        {
            return Err(self
                .refusal(DenyReason::NotAllowlisted(name.to_owned()))
                .into());
        }
        Ok(self.shared.settings.resolver.resolve(name).await?)
    }

    fn check_literal(&self, ip: IpAddr, owner: &ConnectionOwner) -> Result<(), DenyReason> {
        if owner
            .allowlist()
            .is_some_and(|list| !list.contains_address(ip))
        {
            return Err(self.refusal(DenyReason::NotAllowlisted(ip.to_string())));
        }
        Ok(())
    }

    /// Native DNS has no port. Only an authorized answer may be enumerated.
    async fn resolve_name(
        &self,
        name: &str,
        owner: &ConnectionOwner,
    ) -> Result<Vec<IpAddr>, NetworkError> {
        let addresses = self
            .lifetime
            .guard(async {
                match name.parse::<IpAddr>() {
                    Ok(ip) => {
                        self.check_literal(ip, owner)?;
                        Ok(vec![ip])
                    }
                    Err(_) => self.lookup(&name.to_ascii_lowercase(), owner).await,
                }
            })
            .await??;
        if addresses.is_empty() {
            return Err(DnsError::NoAddress.into());
        }
        for &ip in &addresses {
            if !owner
                .exceptions()
                .iter()
                .any(|exception| exception.ip() == ip)
            {
                self.shared
                    .settings
                    .destinations
                    .authorize_resolution(ip)
                    .map_err(|reason| self.refusal(reason))?;
            }
        }
        Ok(addresses)
    }

    /// Resolve once before entering the connection queue. Only the checked
    /// peer and a single attempt can be given to an HTTP transport.
    #[cfg(feature = "rust-guests")]
    pub(super) async fn pin(
        &self,
        owner: ConnectionOwner,
        destination: Destination,
    ) -> Result<PinnedConnection, NetworkError> {
        let peer = self
            .lifetime
            .guard(self.resolve_peer(destination, &owner))
            .await??;
        Ok(self.begin_connect(owner).await?.pin(peer))
    }

    #[cfg(feature = "rust-guests")]
    async fn resolve_peer(
        &self,
        destination: Destination,
        owner: &ConnectionOwner,
    ) -> Result<SocketAddr, NetworkError> {
        let (name, port) = match destination {
            Destination::Address(peer) => {
                self.check_socket(peer, owner, false)?;
                return Ok(peer);
            }
            Destination::Name(name, port) => (name, port),
        };
        let addresses = self.lookup(&name, owner).await?;
        let mut peers = addresses.into_iter().map(|ip| SocketAddr::new(ip, port));
        let first = peers.next().ok_or(DnsError::NoAddress)?;
        for peer in std::iter::once(first).chain(peers) {
            self.authorize(peer, owner.exceptions())?;
        }
        Ok(first)
    }

    /// Waits, first in, first out, until the owner's instance has fewer than its
    /// limit of connections in progress, then takes its open permit, refusing
    /// when the instance already holds its limit of open connections.
    ///
    /// A waiting attempt holds no open permit, and a refused one returns its
    /// place in the queue, so neither can hold anything an instance must wait
    /// for. Dropping the future while it waits leaves the queue.
    pub(super) async fn begin_connect(
        &self,
        owner: ConnectionOwner,
    ) -> Result<ConnectAttempt, NetworkError> {
        let place = self
            .shared
            .pending
            .begin(owner.instance())
            .instrument(tracing::info_span!("connection_queue"));
        let slot = self
            .lifetime
            .guard(place)
            .await?
            .map_err(std::io::Error::other)?;
        let permit = ConnectionPermit {
            holding: self
                .shared
                .open
                .acquire(&owner)
                .map_err(|reason| self.refusal(reason))?,
            open: self.shared.open.clone(),
        };
        Ok(ConnectAttempt {
            policy: self.clone(),
            owner,
            permit,
            _slot: slot,
        })
    }

    async fn dial(
        &self,
        owner: &ConnectionOwner,
        destination: SocketAddr,
    ) -> Result<tokio::net::TcpStream, NetworkError> {
        self.authorize(destination, owner.exceptions())?;
        let stream = self
            .shared
            .settings
            .connector
            .connect(owner, destination)
            .await?;
        let peer = stream.peer_addr()?;
        if connection::canonical_destination(peer)?
            != connection::canonical_destination(destination)?
        {
            return Err(NetworkError::PeerMismatch {
                expected: destination,
                actual: peer,
            });
        }
        self.authorize(peer, owner.exceptions())?;
        Ok(stream)
    }

    fn authorize(&self, address: SocketAddr, exceptions: &[SocketAddr]) -> Result<(), DenyReason> {
        if exceptions.contains(&address) {
            Ok(())
        } else {
            self.shared
                .settings
                .destinations
                .authorize(address)
                .map_err(|reason| self.refusal(reason))
        }
    }

    /// Checks a numeric socket destination, without performing DNS.
    fn check_socket(
        &self,
        address: SocketAddr,
        owner: &ConnectionOwner,
        yielded: bool,
    ) -> Result<(), DenyReason> {
        self.authorize(address, owner.exceptions())?;
        if !yielded {
            self.check_literal(address.ip(), owner)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod testing;
#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn numeric_resolution_checks_authority_without_consulting_dns() {
        let calls = Arc::new(AtomicU64::new(0));
        let service = policy(CountingFailure(calls.clone()));
        let allowed = only(&[]);
        let ip: IpAddr = "8.8.8.8".parse().expect("address");
        assert!(matches!(
            service.resolve_name("8.8.8.8", &allowed).await,
            Err(NetworkError::Denied(DenyReason::NotAllowlisted(_)))
        ));
        assert!(matches!(
            service.resolve_name("127.0.0.1", &unrestricted()).await,
            Err(NetworkError::Denied(DenyReason::AddressDeniedByPolicy(_)))
        ));
        assert_eq!(
            service
                .resolve_name("8.8.8.8", &unrestricted())
                .await
                .expect("allowed address"),
            vec![ip]
        );
        let mapped = service
            .resolve_name("::ffff:8.8.8.8", &only(&["8.8.8.8".into()]))
            .await
            .expect("allowed mapped address");
        assert_eq!(
            mapped,
            vec!["::ffff:8.8.8.8".parse::<IpAddr>().expect("mapped IPv4")]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn host_matching_folds_case_for_native_names_too() {
        let service = policy(Fixed(vec![IpAddr::from([8, 8, 8, 8])]));
        let list = ["*.ExAmple.COM".into()];
        for host in ["EXAMPLE.com", "cdn.EXAMPLE.COM"] {
            service
                .resolve_name(host, &only(&list))
                .await
                .expect("matching name");
        }
        assert!(matches!(
            service.resolve_name("otherEXAMPLE.com", &only(&list)).await,
            Err(NetworkError::Denied(DenyReason::NotAllowlisted(_)))
        ));
    }

    #[tokio::test]
    async fn a_disallowed_dns_name_is_refused_before_the_resolver_can_run() {
        let calls = Arc::new(AtomicU64::new(0));
        let policy = policy(CountingFailure(calls.clone()));
        let result = policy
            .resolve_name("forbidden.test", &only(&["allowed.test".into()]))
            .await;
        assert!(
            matches!(result, Err(NetworkError::Denied(DenyReason::NotAllowlisted(ref host))) if host == "forbidden.test"),
            "a forbidden hostname must be denied before a resolver failure could be exposed"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "denied names must never reach DNS"
        );
    }

    #[tokio::test]
    async fn an_allowed_name_preserves_servfail_after_the_name_policy_passes() {
        let calls = Arc::new(AtomicU64::new(0));
        let policy = policy(CountingFailure(calls.clone()));
        let result = policy
            .resolve_name("allowed.test", &only(&["allowed.test".into()]))
            .await;
        assert!(
            matches!(result, Err(NetworkError::Dns(error)) if error.kind() == isoplane_contracts::guest::native_io::DnsFailure::Temporary),
            "SERVFAIL for an allowed name must remain a retryable resolver failure"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "an allowed name must reach DNS exactly once"
        );
    }

    #[tokio::test]
    async fn public_egress_refuses_transition_and_special_use_destinations_before_dialing() {
        struct UnexpectedDial;
        #[async_trait::async_trait]
        impl Connector for UnexpectedDial {
            async fn connect(
                &self,
                _: &ConnectionOwner,
                destination: SocketAddr,
            ) -> std::io::Result<tokio::net::TcpStream> {
                panic!("denied destination reached the dialer: {destination}")
            }
        }
        let owner =
            ConnectionOwner::new("tenant".into(), isoplane_contracts::identity::InstanceId(1))
                .unwrap();
        for ip in [
            "64:ff9b::1",
            "64:ff9b:1::1",
            "2002::1",
            "2001::1",
            "192.0.0.8",
            "192.88.99.2",
            "168.63.129.16",
            "3fff::1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            let peer = SocketAddr::new(ip, 443);
            let policy = testing::settings(Fixed(vec![peer.ip()]))
                .with_connector(Arc::new(UnexpectedDial))
                .bind();
            assert!(
                matches!(policy.resolve_name("service.example", &unrestricted()).await,
                Err(NetworkError::Denied(DenyReason::AddressDeniedByPolicy(address))) if address == ip),
                "{peer}"
            );
            assert!(
                matches!(policy.dial(&owner, peer).await,
                Err(NetworkError::Denied(DenyReason::AddressDeniedByPolicy(address))) if address == ip),
                "{peer}"
            );
        }
    }

    #[test]
    fn numeric_allowlists_match_only_the_same_ipv4_or_mapped_address() {
        let destinations: PublicDestinations =
            serde_json::from_str(r#"{"nat64_prefix":"64:ff9b::/96"}"#).unwrap();
        let policy = testing::settings(Fixed(vec![]))
            .with_destinations(Arc::new(destinations))
            .bind();
        for (allowed, destination) in [
            ("93.184.216.34", "::ffff:93.184.216.34"),
            ("::ffff:93.184.216.34", "93.184.216.34"),
        ] {
            let address = SocketAddr::new(destination.parse().expect("fixture IP"), 443);
            assert!(policy.check_socket(address, &only(&[allowed.to_owned()]), false).is_ok(), "numeric allowlist must admit its exact IPv4/mapped equivalent: {allowed} -> {destination}");
        }
        for destination in [
            "93.184.216.35",
            "::ffff:93.184.216.35",
            "::93.184.216.34",
            "64:ff9b::5db8:d822",
        ] {
            let address = SocketAddr::new(destination.parse().expect("fixture IP"), 443);
            assert!(matches!(policy.check_socket(address, &only(&["93.184.216.34".to_owned()]), false), Err(DenyReason::NotAllowlisted(_))),
                "numeric equivalence must not authorize a different or merely embedded address: {destination}");
        }
    }

    #[test]
    fn numeric_allowlist_equivalence_cannot_authorize_private_destinations() {
        let policy = policy(Fixed(vec![]));
        let destination = "[::ffff:127.0.0.1]:443"
            .parse()
            .expect("fixture socket address");
        assert!(
            matches!(
                policy.check_socket(destination, &only(&["127.0.0.1".to_owned()]), false),
                Err(DenyReason::AddressDeniedByPolicy(_))
            ),
            "an equivalent numeric allowlist must not bypass the private destination policy"
        );
    }

    fn owner(tenant: &str, instance: u64) -> ConnectionOwner {
        ConnectionOwner::new(
            tenant.into(),
            isoplane_contracts::identity::InstanceId(instance),
        )
        .expect("fixture owner")
    }

    fn limited(in_progress: u64, open: u64) -> Arc<OutboundConnections> {
        Arc::new(
            ConnectionSettings::new(
                Box::new(Fixed(vec![])),
                ConnectionLimits::new(ConnectionCeilings { in_progress, open })
                    .expect("fixture limits"),
            )
            .bind(),
        )
    }

    fn refused(tenant: &str, instance: u64, limit: u64) -> DenyReason {
        DenyReason::OpenConnectionLimit {
            tenant: tenant.into(),
            instance: isoplane_contracts::identity::InstanceId(instance),
            limit,
        }
    }

    fn denial<T>(result: Result<T, NetworkError>) -> Option<DenyReason> {
        match result {
            Err(NetworkError::Denied(reason) | NetworkError::Quota(reason)) => Some(reason),
            _ => None,
        }
    }

    #[tokio::test]
    async fn an_instance_at_its_open_limit_is_refused_and_another_instance_is_not() {
        let policy = limited(2, 2);
        let established = policy
            .begin_connect(owner("a", 1))
            .await
            .expect("the instance's first connection")
            .established();
        let in_progress = policy
            .begin_connect(owner("a", 1))
            .await
            .expect("the instance's second connection");
        assert_eq!(
            denial(policy.begin_connect(owner("a", 1)).await),
            Some(refused("a", 1, 2)),
            "the instance's third open connection is over its limit"
        );
        assert_eq!(
            policy.instance_connections(isoplane_contracts::identity::InstanceId(1)),
            2,
            "a refusal takes no open permit"
        );
        let mut again = std::pin::pin!(policy.begin_connect(owner("a", 1)));
        assert!(
            matches!(poll_once(again.as_mut()), std::task::Poll::Ready(Err(NetworkError::Quota(_)))),
            "a refused attempt returns its place in the queue, so the next is refused at once instead of waiting"
        );
        let sibling = policy
            .begin_connect(owner("a", 2))
            .await
            .expect("another instance of the same tenant has its own limit")
            .established();
        let stranger = policy
            .begin_connect(owner("b", 3))
            .await
            .expect("another tenant's instance has its own limit")
            .established();
        drop(established);
        assert_eq!(
            policy.instance_connections(isoplane_contracts::identity::InstanceId(1)),
            1
        );
        let replacement = policy
            .begin_connect(owner("a", 1))
            .await
            .expect("a released permit admits the instance again");
        drop((in_progress, replacement, sibling, stranger));
        for instance in [1, 2, 3] {
            assert_eq!(
                policy.instance_connections(isoplane_contracts::identity::InstanceId(instance)),
                0,
                "every permit of instance {instance} is returned"
            );
        }
        assert_eq!(
            policy.shared.open.tracked(),
            0,
            "instances without connections keep no entry"
        );
        assert_eq!(policy.shared.pending.tracked(), 0, "and no queue");
    }

    #[tokio::test]
    async fn application_connection_caps_are_bounded_by_the_host_and_include_pending_attempts() {
        for (application_limit, effective_limit) in [(1, 1), (3, 2)] {
            let policy = limited(2, 2);
            let limits = isoplane_contracts::config::Limits {
                instance_open_connections: application_limit,
                ..Default::default()
            };
            let owner = owner("a", 1).with_application_limits(&limits);
            let mut held = Vec::new();
            for _ in 0..effective_limit {
                held.push(
                    policy
                        .begin_connect(owner.clone())
                        .await
                        .expect("within cap"),
                );
            }
            // Release the attempt queue slots while retaining open permits.
            let established: Vec<_> = held
                .into_iter()
                .map(|permit| permit.established())
                .collect();
            assert_eq!(
                denial(policy.begin_connect(owner.clone()).await),
                Some(refused("a", 1, effective_limit))
            );
            drop(established);
            let pending = policy
                .begin_connect(owner.clone())
                .await
                .expect("released capacity");
            assert_eq!(
                policy.instance_connections(owner.instance()),
                1,
                "an unfinished attempt already counts"
            );
            drop(pending);
            assert_eq!(
                policy.instance_connections(owner.instance()),
                0,
                "cancellation frees capacity"
            );
        }
    }

    #[test]
    fn refusals_name_the_instance_its_tenant_and_the_limit() {
        assert_eq!(
            refused("acme", 7, 32).to_string(),
            "instance i7 of tenant `acme` already holds its limit of 32 open outbound \
             connections and was refused another"
        );
    }

    #[tokio::test]
    async fn cancelling_a_task_that_holds_an_open_permit_releases_it() {
        let policy = limited(1, 1);
        let attempt = policy
            .begin_connect(owner("a", 1))
            .await
            .expect("the first connection");
        let (started, running) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _attempt = attempt;
            started
                .send(())
                .expect("the test must observe connection ownership");
            std::future::pending::<()>().await;
        });
        running.await.expect("the connection task must start");
        assert_eq!(
            policy.instance_connections(isoplane_contracts::identity::InstanceId(1)),
            1,
            "the live attempt must hold its permit"
        );
        task.abort();
        let error = task.await.expect_err("aborted connection work must end");
        assert!(
            error.is_cancelled(),
            "connection cancellation must not panic"
        );
        assert_eq!(
            policy.instance_connections(isoplane_contracts::identity::InstanceId(1)),
            0,
            "cancellation must release the open permit"
        );
        assert_eq!(
            policy.shared.pending.tracked(),
            0,
            "and the place in the queue"
        );
    }

    /// Holds each connect until the test opens its gate, announcing it in arrival order.
    struct Gated(tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>);

    #[async_trait::async_trait]
    impl Connector for Gated {
        async fn connect(
            &self,
            _: &ConnectionOwner,
            destination: SocketAddr,
        ) -> std::io::Result<tokio::net::TcpStream> {
            let (open, gate) = tokio::sync::oneshot::channel();
            self.0.send(open).map_err(std::io::Error::other)?;
            gate.await.map_err(std::io::Error::other)?;
            tokio::net::TcpStream::connect(destination).await
        }
    }

    fn poll_once<F: std::future::Future>(
        future: std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    async fn open(
        policy: Arc<OutboundConnections>,
        owner: ConnectionOwner,
        destination: SocketAddr,
    ) -> Result<(tokio::net::TcpStream, ConnectionPermit), NetworkError> {
        let attempt = policy.begin_connect(owner).await?;
        let stream = attempt.connect(destination).await?;
        Ok((stream, attempt.established()))
    }

    #[tokio::test]
    async fn an_attempt_beyond_the_pending_limit_waits_for_one_to_finish() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("loopback peer");
        let peer = listener.local_addr().expect("peer address");
        let (arrivals, mut arrived) = tokio::sync::mpsc::unbounded_channel();
        let policy = Arc::new(
            ConnectionSettings::new(
                Box::new(Fixed(vec![])),
                ConnectionLimits::new(ConnectionCeilings {
                    in_progress: 6,
                    open: 16,
                })
                .expect("fixture limits"),
            )
            .with_connector(Arc::new(Gated(arrivals)))
            .with_destinations(Arc::new(LocalDevelopmentDestinations))
            .bind(),
        );
        let mut attempts: Vec<_> = (0..7)
            .map(|_| Box::pin(open(policy.clone(), owner("a", 1), peer)))
            .collect();
        for attempt in &mut attempts {
            assert!(poll_once(attempt.as_mut()).is_pending());
        }
        let mut gates: Vec<_> = (0..6)
            .map(|index| {
                arrived
                    .try_recv()
                    .unwrap_or_else(|_| panic!("attempt {index} is in progress"))
            })
            .collect();
        assert!(
            arrived.try_recv().is_err(),
            "the seventh attempt waits instead of connecting"
        );
        assert_eq!(
            policy.instance_connections(isoplane_contracts::identity::InstanceId(1)),
            6,
            "a waiting attempt holds no open permit"
        );
        let mut other = Box::pin(open(policy.clone(), owner("a", 2), peer));
        assert!(poll_once(other.as_mut()).is_pending());
        let other_gate = arrived
            .try_recv()
            .expect("another instance's attempt is not queued behind this one's");
        gates
            .remove(0)
            .send(())
            .expect("the first attempt waits at its gate");
        let first = attempts.remove(0);
        let first = first.await.expect("the first attempt connects");
        assert!(poll_once(attempts[5].as_mut()).is_pending());
        let seventh_gate = arrived
            .try_recv()
            .expect("a finished attempt lets the seventh start");
        let mut established = vec![first];
        for gate in gates.into_iter().chain([seventh_gate, other_gate]) {
            gate.send(()).expect("an attempt waits at its gate");
        }
        for attempt in attempts.into_iter().chain([other]) {
            established.push(attempt.await.expect("every queued attempt connects"));
        }
        let mut next = Box::pin(open(policy.clone(), owner("a", 1), peer));
        assert!(poll_once(next.as_mut()).is_pending());
        assert!(
            arrived.try_recv().is_ok(),
            "established connections stop counting, so {} of them do not delay a new attempt",
            established.len()
        );
    }
}

#[cfg(test)]
use super::api::LocalDevelopmentDestinations;
use super::api::PublicDestinations;

mod buffer_sizes;
mod keep_alive;
mod lookup;
mod operations;
mod tcp;
mod transfer;
pub(super) use operations::SocketOperation;

#[cfg(feature = "test-util")]
pub(super) mod fixture;

mod lifetime;
pub use lifetime::NetworkLifetime;
