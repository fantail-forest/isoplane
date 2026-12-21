use isoplane_contracts::identity::DispatchId;
/// A `GuestDispatch` with nothing interesting in it.
pub fn http_dispatch(id: u64) -> isoplane_contracts::guest::invocation::GuestDispatch {
    use isoplane_contracts::guest::invocation::*;
    GuestDispatch {
        dispatch_id: DispatchId::from_number(id),
        kind: DispatchKind::Http(HttpRequest {
            method: "GET".into(),
            url: "https://example.test/x".into(),
            path: "/x".into(),
            query: vec![],
            headers: vec![("host".into(), "example.test".into())],
        }),
        cancel_future: isoplane_contracts::identity::OperationId::NONE,
        occupancy_budget_ms: 30_000,
        pending_futures_limit: 64,
        now_ms: 1_700_000_000_000,
    }
}
