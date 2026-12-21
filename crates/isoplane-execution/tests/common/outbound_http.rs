use isoplane_contracts::guest::imports::HostImport;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use hyper::body::Frame;

use isoplane_contracts::guest::result::{FetchResponse, FutureError, ResultRecord};
use isoplane_contracts::identity::{InstanceId, Revision};
use isoplane_execution::execution_engine::testing::ApplicationUsage;
use isoplane_execution::execution_engine::testing::PendingOperations;
use isoplane_sandbox::wasm_sandbox::testing::{GuestImport, PlatformServices};
use isoplane_sandbox::wasm_sandbox::{
    ConnectionSettings, DenyReason, DestinationPolicy, DnsError, Resolver,
};
use tokio::sync::{mpsc, oneshot, Notify};
use {
    isoplane_execution::execution_engine::testing::{
        InstanceExecution, LivePlatform, ReadySignal, ServingOperations,
    },
    isoplane_sandbox::wasm_sandbox::{testing::ApplicationPolicy, OperationServices},
};

pub async fn deadline<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(30), future)
        .await
        .expect("the HTTP ownership test must not hang")
}

struct Endpoint(SocketAddr);
#[async_trait::async_trait]
impl Resolver for Endpoint {
    async fn resolve(&self, _: &str) -> Result<Vec<std::net::IpAddr>, DnsError> {
        Ok(vec![self.0.ip()])
    }
}
impl DestinationPolicy for Endpoint {
    fn authorize(&self, address: SocketAddr) -> Result<(), DenyReason> {
        if self.0 == address {
            Ok(())
        } else {
            Err(DenyReason::NotAllowlisted(address.to_string()))
        }
    }
}

pub struct Exchange {
    pub headers: oneshot::Sender<()>,
    pub frames: mpsc::UnboundedSender<Result<Frame<Bytes>, std::io::Error>>,
}

pub struct Server {
    pub address: SocketAddr,
    pub requests: mpsc::UnboundedReceiver<Exchange>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub fn url(&self) -> String {
        format!("http://upstream.test:{}/", self.address.port())
    }

    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the HTTP test server must bind");
        let address = listener
            .local_addr()
            .expect("the HTTP test server needs an address");
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.expect("the HTTP test server must accept");
                        let requests = requests_tx.clone();
                        connections.spawn(async move {
                            let service = hyper::service::service_fn(move |_| {
                                let (headers, ready) = oneshot::channel();
                                let (frames, receiver) = mpsc::unbounded_channel();
                                requests.send(Exchange { headers, frames }).expect("the test must observe its request");
                                async move {
                                    ready.await.map_err(std::io::Error::other)?;
                                    let body = http_body_util::StreamBody::new(futures::stream::unfold(receiver, |mut receiver| async move {
                                        receiver.recv().await.map(|frame| (frame, receiver))
                                    }));
                                    Ok::<_, std::io::Error>(hyper::Response::new(body))
                                }
                            });
                            if let Err(error) = hyper::server::conn::http1::Builder::new()
                                .serve_connection(hyper_util::rt::TokioIo::new(socket), service).await {
                                tracing::debug!(%error, "HTTP test peer observed cancellation or a body error");
                            }
                        });
                    }
                    joined = connections.join_next(), if !connections.is_empty() => {
                        joined.expect("a connection was present").expect("the HTTP test server must not panic");
                    }
                }
            }
        });
        Self {
            address,
            requests,
            task,
        }
    }
}

pub fn services(address: SocketAddr) -> Arc<OperationServices> {
    let policy = ConnectionSettings::new(
        Box::new(Endpoint(address)),
        isoplane_harness::uniform_connection_limits(1),
    )
    .with_destinations(Arc::new(Endpoint(address)));
    Arc::new(OperationServices::with_http(
        policy,
        Arc::new(isoplane_sandbox::wasm_sandbox::PlainHttp::new(0)),
    ))
}

#[derive(Default)]
struct Wake(Notify);
impl ReadySignal for Wake {
    fn wake(
        &self,
        _: isoplane_execution::execution_engine::testing::ReadyWork,
    ) -> isoplane_execution::execution_engine::testing::ScheduleResult {
        self.0.notify_one();
        isoplane_execution::execution_engine::testing::ScheduleResult::Queued
    }
}

pub struct Rig {
    pub ctx: Arc<InstanceExecution>,
    pub bindings: LivePlatform,
    pub runtime: Arc<ServingOperations>,
    wake: Arc<Wake>,
}
impl Rig {
    pub fn new(services: Arc<OperationServices>, tenant: &str, instance: InstanceId) -> Self {
        Self::with_budget(services, tenant, instance, 256 * 1024)
    }

    pub fn with_budget(
        services: Arc<OperationServices>,
        tenant: &str,
        instance: InstanceId,
        result_bytes: usize,
    ) -> Self {
        Self::with_limits(services, tenant, instance, result_bytes, Default::default())
    }

    pub fn with_limits(
        services: Arc<OperationServices>,
        tenant: &str,
        instance: InstanceId,
        result_bytes: usize,
        limits: isoplane_contracts::config::Limits,
    ) -> Self {
        let wake = Arc::new(Wake::default());
        let runtime = ServingOperations::for_test(
            services,
            Arc::new(PendingOperations::new(result_bytes)),
            wake.clone(),
        );
        let ctx = Arc::new(InstanceExecution::new(
            instance,
            ApplicationPolicy {
                module: Revision::new("http-owner", "v1"),
                tenant: tenant.into(),
                limits,
                allowlist: None,
            },
            Arc::new(ApplicationUsage::new()),
            Some(runtime.clone()),
        ));
        ctx.begin_dispatch(0, 1);
        Self {
            bindings: ctx.bindings(),
            ctx,
            runtime,
            wake,
        }
    }

    pub fn fetch(&mut self, server: &Server) -> u64 {
        let payload = postcard::to_allocvec(&isoplane_contracts::guest::calls::FetchRequest {
            method: "GET".into(),
            url: server.url(),
            headers: vec![],
            body: vec![],
        })
        .expect("the fetch request must encode");
        self.bindings
            .call_future(GuestImport {
                import: HostImport::HttpFetch,
                payload: &payload,
                scalars: [0; 3],
            })
            .map_or(0, isoplane_contracts::identity::OperationId::number)
    }

    pub fn read(&mut self, handle: u32, max_len: usize) -> u64 {
        self.bindings
            .call_future(GuestImport {
                import: HostImport::HttpBodyRead,
                payload: &[],
                scalars: [u64::from(handle), max_len as u64, 0],
            })
            .map_or(0, isoplane_contracts::identity::OperationId::number)
    }

    pub async fn wait_ready(&self) {
        while !self.runtime.futures().has_ready(self.ctx.instance()) {
            self.wake.0.notified().await;
        }
    }

    pub async fn result<T: serde::de::DeserializeOwned>(&self, id: u64) -> Result<T, FutureError> {
        loop {
            if let Some(ready) = self.runtime.futures().take_ready(self.ctx.instance()) {
                assert_eq!(
                    ready.operation.number(),
                    id,
                    "the host must deliver the requested operation's result"
                );
                return match ready.result {
                    ResultRecord::Ok(bytes) => {
                        Ok(postcard::from_bytes(&bytes).expect("the guest result must decode"))
                    }
                    ResultRecord::Err(error) => Err(error),
                };
            }
            self.wake.0.notified().await;
        }
    }

    pub async fn response(&self, id: u64) -> FetchResponse {
        self.result(id)
            .await
            .expect("the response headers must arrive")
    }
}

/// Registers `activator`'s module. Registering it again replaces the
/// registration, which discards the idle instances of the one it replaces.
pub fn register(
    executor: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    activator: Arc<dyn isoplane_sandbox::wasm_sandbox::testing::InstanceSource>,
) {
    let app = activator.module().app.clone();
    executor
        .register_module(
            "tenant",
            activator,
            isoplane_contracts::config::AppManifest {
                guest_memory_bytes: None,
                resource_limits: Default::default(),
                validation_limits: Default::default(),
                name: app,
                bindings: Default::default(),
            },
        )
        .expect("the HTTP guest must register");
}

pub fn executor(
    services: Arc<OperationServices>,
    activator: Arc<dyn isoplane_sandbox::wasm_sandbox::testing::InstanceSource>,
) -> (
    Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    std::sync::mpsc::Receiver<isoplane_execution::execution_engine::testing::InvocationReply>,
) {
    let module = activator.module().clone();
    let executor = isoplane_execution::execution_engine::ExecutionEngine::new(
        isoplane_harness::fakes::execution_config("outbound-http"),
        services,
    )
    .expect("the HTTP executor must start");
    register(&executor, activator);
    let record = executor.http_record(
        &module,
        isoplane_contracts::guest::invocation::HttpRequest {
            method: "GET".into(),
            url: "https://app.test/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        },
    );
    let response = executor
        .submit(
            &module,
            isoplane_execution::execution_engine::testing::RequestRoute::Handler {
                route: "/".into(),
            },
            record,
        )
        .expect("the dispatch must be admitted");
    (executor, response)
}

pub async fn completed(
    response: std::sync::mpsc::Receiver<
        isoplane_execution::execution_engine::testing::InvocationReply,
    >,
) -> isoplane_execution::execution_engine::testing::InvocationReply {
    tokio::task::spawn_blocking(move || {
        response
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the ExecutionEngine dispatch must complete before its hung-test deadline")
    })
    .await
    .expect("dispatch completion must not panic")
}
