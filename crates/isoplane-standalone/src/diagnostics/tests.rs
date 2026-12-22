use super::*;
use crate::observation::LocalExecutionObserver;
use std::time::{Duration, Instant};

#[tokio::test]
async fn a_live_diagnostics_port_needs_no_routes_and_joins_idle_scrapers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let observer = Arc::new(LocalExecutionObserver::new(Default::default()).unwrap());
    let server = Arc::new(DiagnosticsServer::new(
        listener,
        &Default::default(),
        "trusted-node",
        observer.reader(),
    ));
    let stop = StopSignal::new();
    let task = server.clone();
    let cancel = stop.clone();
    let serving = tokio::spawn(async move { task.run(cancel).await });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (method, path, status, body) in [
        (
            Method::GET,
            "/healthz",
            StatusCode::OK,
            serde_json::json!({"status":"ok"}),
        ),
        (
            Method::POST,
            "/healthz",
            StatusCode::NOT_FOUND,
            serde_json::json!({"error":"not found"}),
        ),
        (
            Method::PUT,
            "/metrics",
            StatusCode::NOT_FOUND,
            serde_json::json!({"error":"not found"}),
        ),
        (
            Method::GET,
            "/private",
            StatusCode::NOT_FOUND,
            serde_json::json!({"error":"not found"}),
        ),
    ] {
        let response = client
            .request(method, format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()[hyper::header::CONTENT_TYPE],
            "application/json"
        );
        let value: serde_json::Value =
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(value, body);
    }
    let mut previous = None;
    for _ in 0..2 {
        let response = client
            .get(format!("{base}/metrics"))
            .header("host", "untrusted.example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[hyper::header::CONTENT_TYPE],
            "text/plain; version=0.0.4"
        );
        let text = response.text().await.unwrap();
        assert!(text.contains("isoplane_trap_rate{node=\"trusted-node\"} 0"));
        assert!(!text.contains("untrusted.example"));
        if let Some(prior) = previous.replace(text.clone()) {
            assert_eq!(text, prior);
        }
    }
    assert!(!server.active.is_empty());
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(server.active.is_empty());
    assert!(server.active.is_closed());
    observer
        .flush(Instant::now() + Duration::from_secs(10))
        .await
        .unwrap();
}
