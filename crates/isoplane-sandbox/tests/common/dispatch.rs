/// A `DispatchRecord` with nothing interesting in it.
pub fn http_dispatch(id: u64) -> isoplane_contracts::guest::invocation::DispatchRecord {
    use isoplane_contracts::guest::invocation::*;
    DispatchRecord {
        dispatch_id: id,
        kind: DispatchKind::Http(HttpRequest {
            method: "GET".into(),
            url: "https://example.test/x".into(),
            path: "/x".into(),
            query: vec![],
            headers: vec![("host".into(), "example.test".into())],
        }),
        cancel_future: 0,
        occupancy_budget_ms: 30_000,
        pending_futures_limit: 64,
        now_ms: 1_700_000_000_000,
    }
}
