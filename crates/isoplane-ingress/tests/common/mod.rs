use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{HeaderMap, Request, StatusCode};
use hyper_util::rt::TokioIo;

use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::identity::{CodeTier, RegistrationTarget};
pub mod fake;

use fake::FakeDispatcher;
use isoplane_ingress::{AdmissionLimits, HTTPServer, IngressMetrics};
use isoplane_local::catalog::RoutePublication;
use tokio::net::TcpStream;

pub struct Rig {
    pub addr: SocketAddr,
    pub proxy: HTTPServer,
    pub recorder: Arc<FakeDispatcher>,
    pub routes: Arc<RoutePublication>,
    pub metrics: Arc<IngressMetrics>,
    server: Option<tokio::task::JoinHandle<Result<(), isoplane_ingress::http_server::HttpError>>>,
}

pub async fn start(
    recorder: Arc<FakeDispatcher>,
    routes: Arc<RoutePublication>,
    cfg: AdmissionLimits,
) -> Rig {
    start_with_dispatcher(recorder.clone(), routes, cfg, recorder).await
}

pub async fn start_with_dispatcher(
    recorder: Arc<FakeDispatcher>,
    routes: Arc<RoutePublication>,
    cfg: AdmissionLimits,
    dispatcher: Arc<dyn InvocationDispatcher>,
) -> Rig {
    let metrics = Arc::new(IngressMetrics::new());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("route setup");
    let addr = listener.local_addr().expect("route setup");
    let proxy = HTTPServer::new(
        routes.catalog(),
        dispatcher,
        metrics.clone(),
        cfg,
        std::sync::Arc::new(tokio::sync::mpsc::channel(1).0),
    );
    let http = proxy.clone();
    let server = tokio::spawn(async move {
        http.run(
            isoplane_ingress::http_server::ListenerSettings {
                socket: listener,
                limits: Default::default(),
                body_idle_secs: isoplane_ingress::http_server::default_body_idle_secs(),
            },
            isoplane_contracts::dispatch::Cancellation::new(),
        )
        .await
    });
    Rig {
        addr,
        proxy,
        recorder,
        routes,
        metrics,
        server: Some(server),
    }
}

impl Rig {
    pub async fn shutdown(&mut self) {
        self.proxy.shutdown();
        if let Some(server) = self.server.take() {
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .expect("proxy shutdown must not leave a hung transport")
                .expect("proxy listener task must not panic")
                .expect("proxy listener must stop successfully");
        }
        self.proxy.wait_for_shutdown().await;
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.proxy.shutdown();
        if let Some(server) = self.server.take() {
            server.abort();
        }
    }
}

pub fn quotes_target(version: &str, tier: CodeTier) -> RegistrationTarget {
    local_target("quotes", version, tier)
}

pub fn local_target(app: &str, version: &str, tier: CodeTier) -> RegistrationTarget {
    isoplane_contracts::identity::RegistrationAuthority::issue()
        .unwrap()
        .publish(
            "acme".into(),
            isoplane_contracts::identity::Revision::new(app, version),
            tier,
            || Some(std::sync::Arc::new(())),
        )
}

/// One installed application on its expected Host.
pub fn standard_routes() -> Arc<RoutePublication> {
    let table = RoutePublication::new();
    table
        .insert(
            quotes_target("v1", CodeTier::Optimized),
            &["quotes.isoplane.dev".into()],
        )
        .expect("route setup");
    Arc::new(table)
}

pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl HttpResponse {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

pub async fn get(
    addr: SocketAddr,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> HttpResponse {
    request(addr, "GET", host, path, headers, Vec::new()).await
}

pub async fn http_connection(
    addr: SocketAddr,
) -> (
    hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<Result<(), hyper::Error>>,
) {
    let stream = TcpStream::connect(addr).await.expect("route setup");
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("HTTP client handshake must succeed");
    (sender, tokio::spawn(connection))
}

pub async fn request(
    addr: SocketAddr,
    method: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> HttpResponse {
    let (mut sender, driver) = http_connection(addr).await;
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = b.body(Full::new(Bytes::from(body))).expect("route setup");
    let resp = sender.send_request(req).await.expect("route setup");
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    drop(sender);
    driver
        .await
        .expect("HTTP client driver must settle")
        .expect("HTTP client connection must finish cleanly");
    HttpResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}
