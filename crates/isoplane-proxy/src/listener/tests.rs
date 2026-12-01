use std::convert::Infallible;

use bytes::Bytes;
use http_body_util::Full;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::*;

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
    let serving = serve_connection(stream, limits, CancellationToken::new(), reply);
    tokio::pin!(serving);
    peer.write_all(b"GET /").await.unwrap();
    assert!(futures::poll!(&mut serving).is_pending());
    let deadline = Duration::from_secs(limits.timeouts.header_timeout_secs.get().into());
    tokio::time::advance(deadline / 2).await;
    peer.write_all(b" HTTP/1.1\r\n").await.unwrap();
    assert!(futures::poll!(&mut serving).is_pending());
    tokio::time::advance(deadline / 2 + Duration::from_millis(1)).await;
    assert!(futures::poll!(&mut serving).is_ready());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_response_write_closes_the_transport() {
    let (mut peer, stream) = duplex(64);
    peer.write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
        .await
        .unwrap();
    let limits = ListenerLimits::default();
    let serving = serve_connection(stream, limits, CancellationToken::new(), |_, _| async {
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
    let serving = serve_http(listener, limits, stop.clone(), connections.clone(), reply);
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
    let serving = serve_connection(stream, limits, CancellationToken::new(), reply);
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
