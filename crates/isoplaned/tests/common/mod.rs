pub mod preparation;
use preparation::LocalDeployment;

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use isoplane_contracts::config::AppManifest;
use isoplane_sandbox::wasm_sandbox::network::DestinationPolicy;
use isoplaned::configuration::{ApplicationPolicy, CommandInputs};
use isoplaned::node::Node;
use tokio::net::TcpStream;

mod protected;
mod runtime_inventory;
pub use protected::directory as private_directory;

pub fn manifest(name: &str) -> AppManifest {
    let engine = CommandInputs::from_toml(include_str!("../fixtures/node.toml"))
        .expect("the test node configuration parses")
        .engine;
    let mut manifest: AppManifest =
        toml::from_str(&format!("name = \"{name}\"")).expect("a minimal manifest is valid");
    manifest.guest_memory_bytes = Some(
        isoplane_contracts::config::GuestMemoryBytes::new(engine.memory_limit_mib << 20)
            .expect("fixture memory"),
    );
    manifest
}

pub fn config(dir: &std::path::Path) -> CommandInputs {
    seed_compiled_runtime(dir);
    bare_config(dir)
}

/// A node for raw-WASM tests that do not consume the shared managed runtime.
pub fn bare_config(dir: &std::path::Path) -> CommandInputs {
    let mut cfg = CommandInputs::from_toml(r#"owner = "acme""#)
        .expect("a configuration naming only its owner");
    cfg.node = "real-node".into();
    cfg.data_dir = dir.to_path_buf();
    cfg.engine = CommandInputs::from_toml(include_str!("../fixtures/node.toml"))
        .expect("the test node configuration parses")
        .engine;
    cfg.preparation = Some(toml::from_str("").unwrap());
    cfg.preparation.as_mut().unwrap().runtimes = Some(runtime_inventory::install(dir));
    cfg.apps = vec![ApplicationPolicy {
        manifest: manifest("quotes"),
        hosts: vec!["quotes.isoplane.dev".into()],
    }];
    cfg
}

/// Gives the node in `dir` the shared runtime Task compiled for the test engine, so that
/// deploying a managed guest prepares it without compiling the runtime again. Links are
/// safe because the compilation cache replaces entries by renaming, never in place.
fn seed_compiled_runtime(dir: &std::path::Path) {
    let artifacts = dir.join("artifacts");
    isoplane_runtime_build::compilation_cache::CompilationCache::create_directory(&artifacts)
        .expect("create the node's private artifact store");
    isoplane_fixtures::link_compiled_runtime(&artifacts);
}

pub struct Rig {
    pub proxy: SocketAddr,
    pub admin: SocketAddr,
    pub node: Arc<Node>,
    _dir: tempfile::TempDir,
    listeners: Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        for listener in &self.listeners {
            listener.abort();
        }
    }
}

impl Rig {
    /// Join cell workers without blocking the test's async executor.
    pub async fn shutdown(mut self) {
        self.node.shutdown();
        for listener in self.listeners.drain(..) {
            listener.abort();
            match listener.await {
                Ok(result) => result.expect("the test listener must not fail"),
                Err(error) => assert!(
                    error.is_cancelled(),
                    "the test listener must stop without panicking: {error}"
                ),
            }
        }
        self.node
            .wait_for_shutdown()
            .await
            .expect("application processes must be reaped");
        tokio::task::spawn_blocking(move || drop(self))
            .await
            .unwrap();
    }
}

/// A node serving `wasm` as `quotes@v1`, deployed through the real pipeline.
pub async fn start_with(wasm: impl Into<preparation::Guest>) -> Rig {
    start_with_policy(wasm, None, |_| {}).await
}

pub async fn start_with_policy(
    wasm: impl Into<preparation::Guest>,
    destinations: Option<Arc<dyn DestinationPolicy>>,
    configure: impl FnOnce(&mut CommandInputs),
) -> Rig {
    let dir = private_directory().expect("a private temporary directory");
    let mut cfg = config(dir.path());
    configure(&mut cfg);
    let node = match destinations {
        Some(policy) => Node::build_with_destinations(cfg, policy),
        None => Node::build(cfg),
    }
    .expect("a real node must assemble");
    node.deploy_locally("quotes", "v1", "acme", manifest("quotes"), wasm)
        .await
        .expect("deploying the module");
    serve(node, dir).await
}

/// `node` on ephemeral proxy and admin ports, serving the routes its deployments published.
pub async fn serve(node: Arc<Node>, dir: tempfile::TempDir) -> Rig {
    let p = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (proxy, admin) = (p.local_addr().unwrap(), a.local_addr().unwrap());
    let listeners = vec![
        tokio::spawn(node.clone().serve(p)),
        tokio::spawn(isoplaned::http::serve_until(
            node.clone(),
            a,
            tokio_util::sync::CancellationToken::new(),
            tokio_util::task::TaskTracker::new(),
        )),
    ];
    Rig {
        proxy,
        admin,
        node,
        _dir: dir,
        listeners,
    }
}

pub struct Resp {
    pub status: StatusCode,
    pub body: String,
    pub headers: hyper::HeaderMap,
}

pub async fn get(addr: SocketAddr, host: &str, path: &str) -> Resp {
    let req = Request::builder()
        .uri(path)
        .header("host", host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    request(addr, req).await
}

pub async fn request(addr: SocketAddr, req: Request<Full<Bytes>>) -> Resp {
    let mut connection = HttpConnection::connect(addr).await;
    let r = connection.request(req).await;
    let status = r.status();
    let headers = r.headers().clone();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// A test client whose connection task is cancelled when its owner is dropped.
pub struct HttpConnection<B = Full<Bytes>> {
    sender: hyper::client::conn::http1::SendRequest<B>,
    driver: tokio::task::JoinHandle<Result<(), hyper::Error>>,
}
impl<B> HttpConnection<B>
where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    pub async fn connect(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address)
            .await
            .expect("test HTTP connection");
        let (sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("test HTTP handshake");
        Self {
            sender,
            driver: tokio::spawn(driver),
        }
    }
    pub async fn request(&mut self, request: Request<B>) -> hyper::Response<hyper::body::Incoming> {
        self.sender
            .send_request(request)
            .await
            .expect("the test response must arrive")
    }
}
impl<B> Drop for HttpConnection<B> {
    fn drop(&mut self) {
        self.driver.abort();
    }
}
