//! Exercise the host-supplied socket path with real framing and cancellation.
use crate::common::{fake::FakeDispatcher, standard_routes};
use isoplane_contracts::{
    dispatch::{Accepted, Cancellation, Invocation, InvocationDispatcher, MatchDeadline, Refusal},
    identity::InvocationTarget,
    observation::{ExecutionEvent, HttpEvent, HttpPhase},
};
use isoplane_ingress::{
    http_server::{Connection, HttpError, IncomingConnections, ListenerSettings},
    AdmissionLimits, HTTPServer,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: quotes.isoplane.dev\r\n\r\n";
const UPLOAD:&[u8]=b"POST / HTTP/1.1\r\nHost: quotes.isoplane.dev\r\nContent-Length: 10\r\nExpect: 100-continue\r\n\r\n";

async fn connect(bytes: &[u8]) -> (TcpStream, Connection) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let bound = IncomingConnections::new(ListenerSettings {
        socket,
        limits: Default::default(),
        body_idle_secs: isoplane_ingress::http_server::default_body_idle_secs(),
    });
    let mut peer = TcpStream::connect(addr).await.unwrap();
    let transport = bound.accept().await;
    peer.write_all(bytes).await.unwrap();
    (peer, transport)
}

fn server(
    dispatch: Arc<dyn InvocationDispatcher>,
) -> (Arc<HTTPServer>, mpsc::Receiver<ExecutionEvent>) {
    let (observer, events) = mpsc::channel(32);
    let server = HTTPServer::new(
        standard_routes().catalog(),
        dispatch,
        Arc::default(),
        AdmissionLimits {
            max_in_flight: 1,
            max_queued: 1,
        },
        Arc::new(observer),
    );
    (server, events)
}

#[tokio::test]
async fn rejected_framing_and_server_stop_have_distinct_connection_errors() {
    let dispatcher = Arc::new(FakeDispatcher::new());
    let (server, mut events) = server(dispatcher.clone());
    let (_peer, first) = connect(b"GET / HTTP/bad\r\n\r\n").await;
    assert!(matches!(
        server.serve(first).await,
        Err(HttpError::Malformed)
    ));
    let (_peer, second) = connect(REQUEST).await;
    server.shutdown();
    assert!(matches!(
        server.serve(second).await,
        Err(HttpError::Shutdown)
    ));
    server.wait_for_shutdown().await;
    assert!(events.try_recv().is_err());
    assert_eq!(dispatcher.http_dispatches(), 0);
}

#[tokio::test(start_paused = true)]
async fn upload_expiry_ends_a_supplied_connection_with_no_final_reply() {
    let dispatcher = Arc::new(FakeDispatcher::new());
    let (server, _events) = server(dispatcher.clone());
    let (mut peer, connection) = connect(UPLOAD).await;
    let serving = tokio::spawn(async move { server.serve(connection).await });
    let mut interim = [0; b"HTTP/1.1 100 Continue\r\n\r\n".len()];
    peer.read_exact(&mut interim).await.unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(matches!(
        serving.await.unwrap(),
        Err(HttpError::UploadTimeout)
    ));
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(dispatcher.http_dispatches(), 0);
}

struct Submissions(mpsc::Sender<(MatchDeadline, Cancellation)>);
#[async_trait::async_trait]
impl InvocationDispatcher for Submissions {
    async fn dispatch(
        &self,
        _target: InvocationTarget,
        _work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        self.0.try_send((deadline, cancel)).unwrap();
        if matches!(deadline, MatchDeadline::None) {
            std::future::pending().await
        } else {
            Err(Refusal::Capacity)
        }
    }
}

#[tokio::test]
async fn the_host_deadline_applies_at_admission_and_reaches_the_dispatcher_unchanged() {
    let (sent, mut requests) = mpsc::channel(2);
    let (server, _events) = server(Arc::new(Submissions(sent)));
    let now = Instant::now();
    let placement = now + Duration::from_secs(120);
    for limit in [now, placement] {
        let (mut peer, connection) = connect(REQUEST).await;
        server
            .serve(connection.single_request(MatchDeadline::At(limit)))
            .await
            .unwrap();
        let mut bytes = String::new();
        peer.read_to_string(&mut bytes).await.unwrap();
        assert!(bytes.starts_with("HTTP/1.1 503"), "{bytes}");
        assert_eq!(
            bytes.to_lowercase().contains("retry-after: 1"),
            limit == placement
        );
    }
    assert!(matches!(requests.try_recv(),Ok((MatchDeadline::At(actual),_)) if actual==placement));
    assert!(
        requests.try_recv().is_err(),
        "expired ingress never dispatched"
    );
}

async fn received(events: &mut mpsc::Receiver<ExecutionEvent>) {
    while let Some(event) = events.recv().await {
        if matches!(
            event,
            ExecutionEvent::Http(HttpEvent {
                phase: HttpPhase::Received,
                ..
            })
        ) {
            return;
        }
    }
    panic!("server closed before receiving the exchange");
}

#[tokio::test]
async fn losing_a_queued_connection_releases_the_wait_and_cancels_no_other_work() {
    let (sent, mut requests) = mpsc::channel(2);
    let (server, mut events) = server(Arc::new(Submissions(sent)));
    let (first, a) = connect(REQUEST).await;
    let active = server.clone();
    let serving = tokio::spawn(async move { active.serve(a).await });
    received(&mut events).await;
    let (deadline, cancel) = requests.recv().await.unwrap();
    assert!(matches!(deadline, MatchDeadline::None));
    let (second, b) = connect(UPLOAD).await;
    let queued = server.clone();
    let waiting = tokio::spawn(async move { queued.serve(b).await });
    received(&mut events).await;
    assert!(
        requests.try_recv().is_err(),
        "the work place must be shared"
    );
    drop(second);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("queued client disconnect")
            .unwrap(),
        Err(HttpError::Disconnected)
    ));
    assert!(!cancel.is_cancelled());
    drop(first);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("active client disconnect")
            .unwrap(),
        Err(HttpError::Disconnected)
    ));
    assert!(cancel.is_cancelled());
    assert!(
        requests.try_recv().is_err(),
        "a departed caller must not dispatch later"
    );
    server.shutdown();
    server.wait_for_shutdown().await;
}

#[tokio::test]
async fn a_queued_request_keeps_its_dispatcher_while_a_project_reloads() {
    use crate::common::quotes_target;
    use isoplane_contracts::identity::CodeTier;
    use isoplane_local::catalog::LocalApplicationCatalog;

    let (reports, _events) = mpsc::channel(64);
    let (server, mut routes) = HTTPServer::reloadable(
        Arc::default(),
        AdmissionLimits {
            max_in_flight: 1,
            max_queued: 1,
        },
        Arc::new(reports),
    );
    let (looked, mut lookups) = mpsc::channel(2);
    let original = LocalApplicationCatalog::project_generation(
        quotes_target("v1", CodeTier::Fast),
        1,
        Some(Box::new(move || {
            looked.try_send(()).unwrap();
            Ok(Arc::new(()))
        })),
    );
    let (attempted, mut attempts) = mpsc::channel(2);
    routes.publish(Arc::new(original), Arc::new(Submissions(attempted)));
    let (first, transport) = connect(REQUEST).await;
    let active = server.clone();
    let serving = tokio::spawn(async move { active.serve(transport).await });
    lookups.recv().await.unwrap();
    assert!(matches!(
        attempts.recv().await,
        Some((MatchDeadline::None, _))
    ));

    let (mut second, queued) = connect(REQUEST).await;
    let waiting = server.clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    let waiting = tokio::spawn(async move {
        waiting
            .serve(queued.single_request(MatchDeadline::At(deadline)))
            .await
    });
    lookups
        .recv()
        .await
        .expect("second head must resolve while work capacity is exhausted");
    assert!(attempts.try_recv().is_err());
    let new = Arc::new(FakeDispatcher::new());
    routes.publish(
        Arc::new(LocalApplicationCatalog::project_generation(
            quotes_target("v2", CodeTier::Fast),
            2,
            None,
        )),
        new.clone(),
    );
    drop(first);
    assert!(matches!(
        serving.await.unwrap(),
        Err(HttpError::Disconnected)
    ));
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut response = String::new();
    second.read_to_string(&mut response).await.unwrap();
    assert_eq!(
        new.http_dispatches(),
        0,
        "a new engine cannot inherit old work"
    );
    assert!(
        matches!(attempts.recv().await,Some((MatchDeadline::At(actual),_)) if actual==deadline)
    );
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");

    let (mut next, transport) = connect(REQUEST).await;
    server
        .serve(transport.single_request(MatchDeadline::None))
        .await
        .unwrap();
    response.clear();
    next.read_to_string(&mut response).await.unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200") && response.contains(r#""version":"v2""#),
        "{response}"
    );
    routes.withdraw();
    let (mut stopped, transport) = connect(REQUEST).await;
    server
        .serve(transport.single_request(MatchDeadline::None))
        .await
        .unwrap();
    response.clear();
    stopped.read_to_string(&mut response).await.unwrap();
    assert!(
        response.starts_with("HTTP/1.1 503") && !response.to_lowercase().contains("retry-after"),
        "{response}"
    );
    assert_eq!(new.http_dispatches(), 1);
    server.shutdown();
    server.wait_for_shutdown().await;
}
