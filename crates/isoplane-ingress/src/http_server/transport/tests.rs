use std::convert::Infallible;

use bytes::Bytes;
use http_body_util::Full;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::task::TaskTracker;

use super::*;

fn transport(limits: ListenerLimits) -> Transport {
    let slot = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
    Transport::new(
        slot,
        limits.timeouts,
        super::super::default_body_idle_secs(),
    )
}

async fn reply(
    _: Request<Incoming>,
    _: CancellationToken,
) -> Result<Response<Full<Bytes>>, Infallible> {
    Ok(Response::new(Full::new(Bytes::from_static(b"healthy"))))
}

#[tokio::test(start_paused = true)]
async fn an_accept_failure_backs_off_then_admits_the_next_connection() {
    let mut attempts = [Err(io::Error::other("accept failed")), Ok(42)].into_iter();
    let accepting = retry_accept("test", || std::future::ready(attempts.next().unwrap()));
    tokio::pin!(accepting);
    assert!(futures::poll!(&mut accepting).is_pending());
    assert_eq!(accepting.await, 42);
}

#[tokio::test(start_paused = true)]
async fn a_partial_header_expires_even_when_the_peer_makes_progress() {
    let (mut peer, stream) = duplex(1024);
    let limits = ListenerLimits::default();
    let connection = transport(limits);
    let deadline = Duration::from_secs(limits.timeouts.header_timeout_secs.get().into());
    // The host owns the accepted socket briefly before it supplies it to HTTP.
    tokio::time::advance(deadline / 3).await;
    let serving = connection.serve(stream, CancellationToken::new(), |incoming| {
        reply(incoming.request, incoming.expired)
    });
    tokio::pin!(serving);
    peer.write_all(b"GET /").await.unwrap();
    assert!(futures::poll!(&mut serving).is_pending());
    tokio::time::advance(deadline / 3).await;
    peer.write_all(b" HTTP/1.1\r\n").await.unwrap();
    assert!(futures::poll!(&mut serving).is_pending());
    tokio::time::advance(deadline / 3 + Duration::from_millis(1)).await;
    assert!(futures::poll!(&mut serving).is_ready());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_response_write_closes_the_transport() {
    let (mut peer, stream) = duplex(64);
    peer.write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    let limits = ListenerLimits::default();
    let serving = transport(limits).serve(stream, CancellationToken::new(), |_| async {
        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(vec![0; 1024]))))
    });
    tokio::pin!(serving);
    assert!(futures::poll!(&mut serving).is_pending());
    let mut head = [0; 12];
    peer.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");
    assert!(futures::poll!(&mut serving).is_pending());
    tokio::time::advance(Duration::from_secs(
        u64::from(limits.timeouts.write_idle_secs.get()) + 1,
    ))
    .await;
    assert!(futures::poll!(&mut serving).is_ready());
}

#[path = "../../../tests/common/fake.rs"]
mod fake;

async fn probe_peer(proxy: crate::HTTPServer) -> hyper::StatusCode {
    use http_body_util::BodyExt;
    let (peer, stream) = duplex(4096);
    let server =
        transport(ListenerLimits::default()).serve(stream, CancellationToken::new(), |incoming| {
            proxy.respond(incoming)
        });
    let client = async {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(peer))
            .await
            .unwrap();
        let request = Request::builder()
            .uri("/")
            .header("host", "peer.example")
            .header("connection", "close")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let exchange = async {
            let response = sender.send_request(request).await.unwrap();
            let status = response.status();
            response.into_body().collect().await.unwrap();
            status
        };
        let (status, closed) = tokio::join!(exchange, connection);
        closed.unwrap();
        status
    };
    let (server, status) = tokio::join!(server, client);
    server.unwrap();
    status
}

#[tokio::test]
async fn a_delivery_slot_is_released_on_flush_while_the_connection_stays_open() {
    use isoplane_contracts::identity::CodeTier;
    let routes = isoplane_local::catalog::RoutePublication::new();
    for (app, host) in [("app", "test"), ("peer", "peer.example")] {
        routes
            .insert(
                isoplane_contracts::identity::RegistrationAuthority::issue(
                    "tenant".into(),
                    isoplane_contracts::identity::Revision::new(app, "v1"),
                )
                .unwrap()
                .publish(CodeTier::Fast, || Some(std::sync::Arc::new(()))),
                &[host.into()],
            )
            .unwrap();
    }
    let dispatcher = Arc::new(fake::FakeDispatcher::new());
    let proxy = crate::HTTPServer::new(
        routes.catalog(|_| {}),
        dispatcher.clone(),
        Arc::new(crate::IngressMetrics::new()),
        crate::AdmissionLimits {
            max_in_flight: 1,
            max_queued: 0,
        },
        std::sync::Arc::new(tokio::sync::mpsc::channel(1).0),
    );
    let (mut peer, stream) = duplex(64);
    peer.write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    let serving =
        transport(ListenerLimits::default()).serve(stream, CancellationToken::new(), |incoming| {
            proxy.respond(incoming)
        });
    tokio::pin!(serving);
    assert!(futures::poll!(&mut serving).is_pending());
    let (mut slow_peer, slow_stream) = duplex(64);
    slow_peer
        .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    let second = transport(ListenerLimits::default()).serve(
        slow_stream,
        CancellationToken::new(),
        |incoming| proxy.respond(incoming),
    );
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    assert_eq!(dispatcher.http_dispatches(), 2);
    assert_eq!(
        probe_peer(proxy.clone()).await,
        hyper::StatusCode::SERVICE_UNAVAILABLE
    );

    let mut received = Vec::new();
    let mut bytes = [0; 64];
    while let Some(read) = futures::FutureExt::now_or_never(peer.read(&mut bytes)) {
        let count = read.unwrap();
        assert_ne!(count, 0, "the first connection should stay open");
        received.extend_from_slice(&bytes[..count]);
        assert!(futures::poll!(&mut serving).is_pending());
    }
    assert!(received.starts_with(b"HTTP/1.1 200"));
    assert!(
        received.ends_with(b"}"),
        "the complete JSON payload was delivered"
    );
    assert_eq!(probe_peer(proxy.clone()).await, hyper::StatusCode::OK);
}

#[tokio::test]
async fn a_full_listener_waits_for_a_socket_to_close_before_admitting_another() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = TaskTracker::new();
    let stop = CancellationToken::new();
    let limits = ListenerLimits {
        max_connections: NonZeroUsize::MIN,
        ..Default::default()
    };
    let first = TcpStream::connect(address).await.unwrap();
    let mut second = TcpStream::connect(address).await.unwrap();
    let incoming = IncomingConnections::new(ListenerSettings {
        socket: listener,
        limits,
        body_idle_secs: super::super::default_body_idle_secs(),
    });
    let serving = incoming.listen(&stop, |connection| {
        connections.spawn(connection.respond(stop.clone(), reply));
    });
    tokio::pin!(serving);
    assert!(futures::poll!(&mut serving).is_pending());
    assert_eq!(connections.len(), 1);
    drop(first);
    connections.close();
    connections.wait().await;
    second
        .write_all(b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    assert!(futures::poll!(&mut serving).is_pending());
    let mut response = String::new();
    second.read_to_string(&mut response).await.unwrap();
    assert!(response.ends_with("healthy"));
    stop.cancel();
    serving.await;
}

#[tokio::test(start_paused = true)]
async fn an_idle_keep_alive_connection_expires_after_its_response() {
    let (mut peer, stream) = duplex(1024);
    let limits = ListenerLimits::default();
    let serving = transport(limits).serve(stream, CancellationToken::new(), |incoming| {
        reply(incoming.request, incoming.expired)
    });
    tokio::pin!(serving);
    peer.write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    assert!(futures::poll!(&mut serving).is_pending());
    let mut response = [0; 1024];
    let count = peer.read(&mut response).await.unwrap();
    assert!(response[..count].ends_with(b"healthy"));
    tokio::time::advance(Duration::from_secs(
        u64::from(limits.timeouts.header_timeout_secs.get()) + 1,
    ))
    .await;
    assert!(futures::poll!(&mut serving).is_ready());
}
