use isoplane_contracts::guest::imports::HostImport;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::guest::calls::FetchRequest;

use isoplane_contracts::guest::result::{FetchResponse, FutureError, ResultRecord};
use isoplane_sandbox::wasm_sandbox::testing::{GuestImport, PlatformServices};

use isoplane_execution::execution_engine::testing::ApplicationUsage;
use isoplane_execution::execution_engine::testing::{PendingOperations, INVALID_FUTURE};
use isoplane_harness::fakes::*;
use isoplane_harness::logging::GuestLogs;
use isoplane_sandbox::wasm_sandbox::ConnectionSettings;
use {
    isoplane_contracts::identity::{InstanceId, Revision},
    isoplane_sandbox::wasm_sandbox::Resolver,
};
use {
    isoplane_execution::execution_engine::testing::{
        InstanceExecution, LivePlatform, ServingOperations,
    },
    isoplane_sandbox::wasm_sandbox::{testing::ApplicationPolicy, OperationServices},
};

struct Fixed(Vec<std::net::IpAddr>);
#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn resolve(
        &self,
        _h: &str,
    ) -> Result<Vec<std::net::IpAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
        Ok(self.0.clone())
    }
}

struct Vt {
    ctx: Arc<InstanceExecution>,
    bindings: LivePlatform,
    futures: Arc<PendingOperations>,
    fetcher: Arc<FakeFetcher>,
    wake: Arc<RecordingWake>,
}

fn vtable(
    limits: isoplane_contracts::config::Limits,
    resolve_to: &str,
    allowlist: Option<Vec<String>>,
) -> Vt {
    vtable_with_resolver(
        limits,
        Box::new(Fixed(vec![resolve_to
            .parse()
            .expect("the fixture address must parse")])),
        allowlist,
    )
}

fn vtable_with_resolver(
    limits: isoplane_contracts::config::Limits,
    resolver: Box<dyn Resolver>,
    allowlist: Option<Vec<String>>,
) -> Vt {
    let fetcher = Arc::new(FakeFetcher::default());
    let egress =
        ConnectionSettings::new(resolver, isoplane_harness::uniform_connection_limits(1024));
    let services = Arc::new(OperationServices::with_http(egress, fetcher.clone()));
    let futures = Arc::new(PendingOperations::new(256 * 1024));
    let wake = Arc::new(RecordingWake::default());
    let meters = Arc::new(ApplicationUsage::new());
    let rt = ServingOperations::for_test(services, futures.clone(), wake.clone());
    let ctx = Arc::new(InstanceExecution::new(
        InstanceId::fixture(1),
        ApplicationPolicy {
            module: Revision::new("app", "v1"),
            tenant: "acme".into(),
            limits,
            allowlist: allowlist.map(Into::into),
        },
        meters,
        Some(rt),
    ));
    ctx.begin_dispatch(1_000, 1);
    let bindings = ctx.bindings();
    Vt {
        ctx,
        bindings,
        futures,
        fetcher,
        wake,
    }
}

fn fetch_payload(url: &str) -> Vec<u8> {
    postcard::to_allocvec(&FetchRequest {
        method: "GET".into(),
        url: url.into(),
        headers: vec![],
        body: vec![],
    })
    .unwrap()
}

async fn settle(v: &Vt, id: u64) -> ResultRecord {
    for _ in 0..500 {
        if let Some(ready) = v.futures.take_ready(v.ctx.instance()) {
            assert_eq!(
                ready.operation.number(),
                id,
                "the ready result is the future being awaited"
            );
            return ready.result;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("future {id} never settled");
}

#[tokio::test]
async fn fetch_to_a_private_address_is_denied_through_the_future() {
    let mut v = vtable(
        isoplane_contracts::config::Limits::default(),
        "10.0.0.5",
        None,
    );
    let id = v
        .bindings
        .call_future(GuestImport {
            import: HostImport::HttpFetch,
            payload: &fetch_payload("http://internal.example/"),
            scalars: [0; 3],
        })
        .map_or(0, isoplane_contracts::identity::OperationId::number);
    assert_ne!(id, INVALID_FUTURE, "the fetch was allocated a future");
    match settle(&v, id).await {
        ResultRecord::Err(FutureError::Denied(msg)) => {
            assert!(msg.contains("10.0.0.5"), "{msg}");
        }
        other => panic!("SSRF target was not denied: {other:?}"),
    }
    assert!(
        v.fetcher.connected_to.lock().is_empty(),
        "the host connected to a private address"
    );
}

#[tokio::test]
async fn the_fetch_connects_to_the_pinned_address() {
    let mut v = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let id = v
        .bindings
        .call_future(GuestImport {
            import: HostImport::HttpFetch,
            payload: &fetch_payload("http://example.com/"),
            scalars: [0; 3],
        })
        .map_or(0, isoplane_contracts::identity::OperationId::number);
    let res = settle(&v, id).await;
    let ResultRecord::Ok(bytes) = res else {
        panic!("fetch failed: {res:?}")
    };
    let resp: FetchResponse = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(resp.status, 200, "the fake fetcher answers 200");
    assert_eq!(
        *v.fetcher.connected_to.lock(),
        vec!["93.184.216.34:80".parse::<SocketAddr>().unwrap()],
        "the fetcher did not use the pinned address"
    );
}

#[tokio::test]
async fn a_host_off_the_allowlist_is_refused() {
    let mut v = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        Some(vec!["api.example.com".into()]),
    );
    let id = v
        .bindings
        .call_future(GuestImport {
            import: HostImport::HttpFetch,
            payload: &fetch_payload("http://evil.example/"),
            scalars: [0; 3],
        })
        .map_or(0, isoplane_contracts::identity::OperationId::number);
    match settle(&v, id).await {
        ResultRecord::Err(FutureError::Denied(m)) => assert!(m.contains("allowlist"), "{m}"),
        other => panic!("allowlist not enforced: {other:?}"),
    }
}

#[tokio::test]
async fn logging_enforces_the_dispatch_byte_limit() {
    isoplane_harness::logging::LogCapture::global();
    let mut v = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let line = vec![b'x'; 512];
    for _ in 0..200 {
        v.bindings.call_sync(GuestImport {
            import: HostImport::LogEmit,
            payload: &line,
            scalars: [2, 0, 0],
        });
    }
    assert_eq!(v.ctx.logs().len(), 200);
    let before = v.ctx.logs().len();
    let big = vec![b'y'; 256 * 1024];
    for _ in 0..4 {
        v.bindings.call_sync(GuestImport {
            import: HostImport::LogEmit,
            payload: &big,
            scalars: [2, 0, 0],
        });
    }
    assert!(
        v.ctx.logs().len() <= before + 1,
        "the per-dispatch log byte cap did not bite"
    );
}

#[tokio::test]
async fn completions_signal_the_wake_router() {
    let mut v = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let id = v
        .bindings
        .call_future(GuestImport {
            import: HostImport::ClockDeadlineIn,
            payload: &[],
            scalars: [1, 0, 0],
        })
        .map_or(0, isoplane_contracts::identity::OperationId::number);
    for _ in 0..500 {
        if !v.wake.signalled.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(
        *v.wake.signalled.lock(),
        vec![v.ctx.instance()],
        "the completion signalled the owning instance once"
    );
    assert!(
        matches!(settle(&v, id).await, ResultRecord::Ok(_)),
        "the fetch succeeds"
    );
}

#[tokio::test]
async fn live_entropy_draws_differ_across_calls_and_instances() {
    let mut a = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let mut b = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let mut seen = std::collections::HashSet::new();
    let mut buf = [0u8; 32];
    for _ in 0..100 {
        for v in [&mut a, &mut b] {
            let n = v.bindings.call_fill(
                GuestImport {
                    import: HostImport::EntropyFill,
                    payload: &[],
                    scalars: [0; 3],
                },
                &mut buf,
            );
            assert_eq!(n.expect("live entropy"), 32, "the whole buffer is filled");
            assert!(seen.insert(buf.to_vec()), "entropy repeated");
        }
    }
    assert_eq!(seen.len(), 200, "every draw is distinct");
}

struct FailedDns;
#[async_trait::async_trait]
impl Resolver for FailedDns {
    async fn resolve(
        &self,
        _: &str,
    ) -> Result<Vec<std::net::IpAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
        Err(isoplane_sandbox::wasm_sandbox::DnsError::NoAddress)
    }
}

#[tokio::test]
async fn an_http_dns_failure_is_io_and_does_not_count_as_a_policy_denial() {
    let mut v = vtable_with_resolver(
        isoplane_contracts::config::Limits::default(),
        Box::new(FailedDns),
        None,
    );
    let id = v
        .bindings
        .call_future(GuestImport {
            import: HostImport::HttpFetch,
            payload: &fetch_payload("http://absent.test/"),
            scalars: [0; 3],
        })
        .map_or(0, isoplane_contracts::identity::OperationId::number);
    assert!(
        matches!(settle(&v, id).await, ResultRecord::Err(FutureError::Io(_))),
        "a resolver failure must be reported as I/O rather than a destination refusal"
    );
    let runtime = v.ctx.test_runtime();
    assert_eq!(
        runtime.metrics().egress_denials,
        0,
        "a missing DNS name must not inflate destination policy denials"
    );
    assert_eq!(
        runtime.services().instance_connections(v.ctx.instance()),
        0,
        "a failed DNS lookup must hold no connection permit"
    );
    assert!(
        v.fetcher.connected_to.lock().is_empty(),
        "HTTP must not dial after DNS failed"
    );
}

#[tokio::test]
async fn cancelling_a_future_through_the_import_cannot_affect_another_instance() {
    let mut owner = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let future = owner
        .bindings
        .call_future(GuestImport {
            import: HostImport::ClockDeadlineIn,
            payload: &[],
            scalars: [60_000, 0, 0],
        })
        .map_or(0, isoplane_contracts::identity::OperationId::number);
    let other_context = isoplane_harness::fakes::instance_on(
        InstanceId::fixture(2),
        isoplane_contracts::config::Limits::default(),
        Some(owner.ctx.test_runtime().clone()),
    );
    other_context.begin_dispatch(1_000, 1);
    let mut other = other_context.bindings();
    let cancel = || GuestImport {
        import: HostImport::FutureCancel,
        payload: &[],
        scalars: [future, 0, 0],
    };
    other.call_sync(cancel());
    assert_eq!(owner.futures.pending_total(owner.ctx.instance()), 1);
    owner.bindings.call_sync(cancel());
    assert_eq!(owner.futures.pending_total(owner.ctx.instance()), 0);
    owner.bindings.call_sync(cancel());
    assert_eq!(owner.futures.pending_total(owner.ctx.instance()), 0);
    assert_eq!(owner.ctx.take_trap(), None);
}

#[tokio::test]
async fn aggregate_future_pressure_refuses_allocation_without_trapping_other_requests() {
    let mut v = vtable(
        isoplane_contracts::config::Limits::default(),
        "93.184.216.34",
        None,
    );
    let allocate = |bindings: &mut LivePlatform| {
        bindings
            .call_future(GuestImport {
                import: HostImport::ClockDeadlineIn,
                payload: &[],
                scalars: [600_000, 0, 0],
            })
            .map_or(0, isoplane_contracts::identity::OperationId::number)
    };
    let first = allocate(&mut v.bindings);
    assert_ne!(first, INVALID_FUTURE);
    let mut retained = Vec::new();
    while let Ok(id) = v
        .futures
        .alloc(v.ctx.instance(), 2, "clock_deadline_in", u32::MAX)
    {
        retained.push(id);
    }
    assert!(!retained.is_empty());
    assert_eq!(allocate(&mut v.bindings), INVALID_FUTURE);
    assert_eq!(
        v.ctx.take_trap(),
        None,
        "shared pressure must not kill the instance"
    );
    assert!(v.futures.cancel_owned(v.ctx.instance(), retained[0].into()));
    assert_ne!(
        allocate(&mut v.bindings),
        INVALID_FUTURE,
        "released capacity allows progress"
    );
    v.futures.release_instance(v.ctx.instance());
}
