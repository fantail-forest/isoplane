use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use isoplane_contracts::{config::LifecycleTier, identity::InstanceId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::common;

pub(super) struct Client {
    pub(super) response: Response<Incoming>,
    _connection: common::HttpConnection,
}

async fn start() -> (common::Rig, TcpListener) {
    start_with_config(|_| {}).await
}

async fn start_with_config(
    configure: impl FnOnce(&mut isoplane_standalone::testing::CommandInputs),
) -> (common::Rig, TcpListener) {
    let gate = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the test must own its release endpoint");
    let endpoint = gate.local_addr().expect("the gate must have an address");
    let rig = common::start_with_policy(
        common::preparation::Guest::from("isoplane_guest_aspnet"),
        Some(Arc::new(crate::owned_endpoint::OwnedEndpoint(endpoint))),
        |cfg| {
            configure(cfg);
            cfg.engine.max_instances = 2;
            cfg.host.execution.requests_per_instance = std::num::NonZeroU16::MIN;
            cfg.response_queue_bytes = 1;
        },
    )
    .await;
    (rig, gate)
}

pub(super) async fn first_chunk(address: std::net::SocketAddr, gate: &TcpListener) -> Client {
    let mut connection = common::HttpConnection::connect(address).await;
    let request = Request::builder()
        .uri(format!(
            "/stream?port={}",
            gate.local_addr().expect("gate address").port()
        ))
        .header("host", "quotes.isoplane.dev")
        .body(Full::new(Bytes::new()))
        .expect("valid streaming request");
    let response = connection.request(request).await;
    let mut client = Client {
        response,
        _connection: connection,
    };
    assert_eq!(
        client.response.status(),
        StatusCode::OK,
        "the managed endpoint must start a successful response"
    );
    let first = client
        .response
        .body_mut()
        .frame()
        .await
        .expect("the first chunk must arrive before release")
        .expect("the first chunk must not be an error");
    assert_eq!(
        first.into_data().expect("the first frame must carry data"),
        Bytes::from_static(b"A"),
        "the client must receive A before the test releases B"
    );
    client
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_managed_response_delivers_a_chunk_before_its_awaited_gate_is_released() {
    let (rig, gate) = start().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut client = first_chunk(rig.proxy, &gate).await;
        let (mut peer, _) = gate
            .accept()
            .await
            .expect("the guest must await the owned gate");
        peer.write_all(&[1])
            .await
            .expect("release B after observing A");
        let remaining = client
            .response
            .body_mut()
            .collect()
            .await
            .expect("the completed body must be valid")
            .to_bytes();
        assert_eq!(
            remaining,
            Bytes::from_static(b"B"),
            "the gate release must produce B and clean EOF"
        );
    })
    .await
    .expect("incremental delivery must not wait for the unreleased gate");
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trap_after_response_headers_aborts_the_body_instead_of_reporting_clean_eof() {
    let (rig, gate) = start().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut client = first_chunk(rig.proxy, &gate).await;
        let (mut peer, _) = gate.accept().await.expect("the guest must reach its gate");
        peer.write_all(&[0])
            .await
            .expect("trigger the fixture's post-header exception");
        assert!(
            client.response.body_mut().collect().await.is_err(),
            "a post-header guest trap must abort the response body"
        );
    })
    .await
    .expect("a post-header trap must end the response");
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_a_streaming_client_releases_guest_io_and_dispatch_futures() {
    let (rig, gate) = start().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        let client = first_chunk(rig.proxy, &gate).await;
        let (mut peer, _) = gate.accept().await.expect("the guest must await the gate");
        drop(client);
        let mut byte = [0];
        assert_eq!(
            peer.read(&mut byte)
                .await
                .expect("the gate connection must close"),
            0,
            "client disconnect must release the guest's pending TCP connection"
        );
        let executor = rig.node.engine();
        while executor.futures().live_futures() != 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            executor.futures().live_futures(),
            0,
            "client disconnect must release every dispatch-owned future"
        );
    })
    .await
    .expect("client drop must clean up without requiring the gate to release");
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parked_application_queues_within_its_budget_after_routing() {
    let (rig, gate) = start_with_config(|cfg| {
        let mut peer = cfg.apps[0].clone();
        peer.manifest.name = "peer".into();
        peer.hosts = vec!["peer.example".into()];
        cfg.apps.push(peer);
    })
    .await;
    use common::preparation::LocalDeployment;
    rig.node
        .deploy_locally(
            "peer",
            "v1",
            "acme",
            common::manifest("peer"),
            common::preparation::Guest::from("isoplane_guest_aspnet"),
        )
        .await
        .expect("deploy dormant peer");
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut client = first_chunk(rig.proxy, &gate).await;
        let (mut peer, _) = gate.accept().await.expect("first stream parked");
        let _second_client = first_chunk(rig.proxy, &gate).await;
        let probe = || common::get(rig.proxy, "quotes.isoplane.dev", "/");
        let mut first = Box::pin(probe());
        let mut second = Box::pin(probe());
        let (denied, queued) = tokio::select! {
            denied = &mut first => (denied, second),
            denied = &mut second => (denied, first),
        };
        assert_eq!(denied.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            common::get(rig.proxy, "unrouted.invalid", "/").await.status,
            StatusCode::NOT_FOUND
        );
        peer.write_all(&[1]).await.expect("release response");
        client
            .response
            .body_mut()
            .collect()
            .await
            .expect("response completion");
        assert_eq!(queued.await.status, StatusCode::OK);
        let executor = rig.node.engine();
        while !executor.reclamation_candidates().iter().any(|candidate| {
            candidate.kind == isoplane_execution::execution_engine::testing::ReclaimKind::Idle
        }) {
            tokio::task::yield_now().await;
        }
        let peer_response = common::get(rig.proxy, "peer.example", "/").await;
        assert_eq!(
            peer_response.status,
            StatusCode::OK,
            "the dormant peer must be able to activate after the warm handler finishes"
        );
    })
    .await
    .expect("stream admission must settle after release");
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_http_response_is_ineligible_for_eviction_while_waiting_on_guest_io() {
    let (rig, gate) = start().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut client = first_chunk(rig.proxy, &gate).await;
        let (mut peer, _) = gate.accept().await.expect("the guest must await the gate");
        let executor = rig.node.engine().clone();
        let instance = *executor
            .resident_ids()
            .first()
            .expect("the streaming guest must remain resident");
        let slot = executor.slot(instance).expect("streaming slot");
        while slot.state() != LifecycleTier::Parked || slot.parks() == 0 {
            tokio::task::yield_now().await;
        }
        assert!(executor
            .reclamation_candidates()
            .iter()
            .all(|candidate| candidate.instance != instance));
        peer.write_all(&[1]).await.expect("release response");
        client
            .response
            .body_mut()
            .collect()
            .await
            .expect("the protected stream must remain usable");
    })
    .await
    .expect("the protected stream must make progress");
    rig.shutdown().await;
}

/// Waits for an instance whose dispatch has run and parked waiting on nothing but its
/// requester leaving. A slot is Parked from creation, so only its count of parks tells a
/// finished slice from one that has not started.
async fn awaiting_departure(
    executor: &isoplane_execution::execution_engine::ExecutionEngine,
) -> InstanceId {
    let futures = executor.futures();
    loop {
        if let Some(id) = executor.resident_ids().into_iter().find(|id| {
            executor
                .slot(*id)
                .is_some_and(|slot| slot.parks() > 0 && slot.state() == LifecycleTier::Parked)
                && !futures.has_runnable(*id)
                && futures.pending_total(*id) == 1
                && futures.pending_for_import(*id, "ctx_cancel") == 1
        }) {
            return id;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_a_requester_before_headers_cancels_the_parked_dispatch() {
    let (rig, _gate) = start().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        let address = rig.proxy;
        let request =
            tokio::spawn(
                async move { common::get(address, "quotes.isoplane.dev", "/cancel").await },
            );
        let executor = rig.node.engine();
        awaiting_departure(executor).await;
        request.abort();
        assert!(
            matches!(request.await, Err(error) if error.is_cancelled()),
            "the requester must leave before headers arrive"
        );
        while executor.counters().measured_dispatches() == 0
            || executor.futures().live_futures() != 0
        {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            executor.futures().live_futures(),
            0,
            "pre-header disconnect must release the parked dispatch's futures"
        );
    })
    .await
    .expect("pre-header disconnect must end the dispatch");
    rig.shutdown().await;
}

/// What a handler saw after its requester left, as the next request on its instance reports
/// it, and the outcomes the executor recorded for the departed dispatch.
struct Departure {
    seen: String,
    outcomes: BTreeMap<(&'static str, u16), u64>,
}

/// Sends `path`, leaves once its dispatch parks, and reports the departure.
async fn depart(rig: &common::Rig, path: &'static str) -> Departure {
    let address = rig.proxy;
    let request =
        tokio::spawn(async move { common::get(address, "quotes.isoplane.dev", path).await });
    let executor = rig.node.engine();
    let parked = awaiting_departure(executor).await;
    request.abort();
    assert!(
        matches!(request.await, Err(error) if error.is_cancelled()),
        "the requester must leave before headers arrive"
    );
    while executor.counters().dispatch_outcomes().is_empty()
        || executor.futures().live_futures() != 0
    {
        tokio::task::yield_now().await;
    }
    let outcomes = executor.counters().dispatch_outcomes();
    let report = common::get(address, "quotes.isoplane.dev", "/departure").await;
    assert_eq!(report.status, StatusCode::OK, "{}", report.body);
    assert_eq!(
        executor.resident_ids(),
        [parked],
        "the instance that served the departed requester serves the next one"
    );
    assert_eq!(executor.metrics().traps, 0, "no trap is counted");
    Departure {
        seen: report.body,
        outcomes,
    }
}

async fn departure(rig: common::Rig, path: &'static str) -> Departure {
    let departure = tokio::time::timeout(Duration::from_secs(30), depart(&rig, path))
        .await
        .expect("the departed dispatch must end");
    rig.shutdown().await;
    assert_eq!(
        departure.outcomes,
        BTreeMap::from([(("request_cancelled", 499), 1)]),
        "the departed dispatch is recorded as its requester leaving, not as failed"
    );
    departure
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_written_after_its_requester_left_is_discarded_without_failing_the_dispatch() {
    let departure = departure(start().await.0, "/departed/write").await;
    assert_eq!(departure.seen, "aborted;written");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_given_the_cancelled_request_token_throws_operation_cancelled() {
    let departure = departure(start().await.0, "/departed/write-cancelled").await;
    assert_eq!(departure.seen, "aborted;OperationCanceledException");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_response_returned_after_its_requester_left_is_discarded() {
    let departure = departure(start().await.0, "/departed/return").await;
    assert_eq!(departure.seen, "aborted;returned");
}

async fn start_plain() -> common::Rig {
    common::start_with(common::preparation::Guest::from(
        "isoplane_guest_dotnet_node",
    ))
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_handler_buffered_response_after_its_requester_left_is_discarded() {
    let departure = departure(start_plain().await, "/departed/return").await;
    assert_eq!(departure.seen, "aborted;returned");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_handler_stream_drops_untokened_writes_and_cancels_tokened_ones_after_departure() {
    let departure = departure(start_plain().await, "/departed/stream").await;
    assert_eq!(departure.seen, "aborted;written;OperationCanceledException");
}
