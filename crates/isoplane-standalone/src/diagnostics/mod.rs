//! Operator HTTP goes directly to a read-only scrape or a liveness response.
#[cfg(test)]
mod measurements;
mod prometheus;

use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use tokio::net::TcpListener;

use crate::configuration::DiagnosticListener;
use crate::observation::LocalExecutionObserver;
use isoplane_ingress::http_server::{
    default_body_idle_secs, IncomingConnections, ListenerSettings,
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

type AdminBody = BoxBody<Bytes, Infallible>;

fn json(status: StatusCode, v: serde_json::Value) -> Response<AdminBody> {
    let body = serde_json::to_vec_pretty(&v).expect("a serde_json::Value always serialises");
    let mut resp = Response::new(Full::new(Bytes::from(body)).boxed());
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    resp
}

fn plain(status: StatusCode, body: String) -> Response<AdminBody> {
    let mut resp = Response::new(Full::new(Bytes::from(body)).boxed());
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    resp
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DiagnosticsError {
    #[error("diagnostic listener failed: {0}")]
    ListenerFailed(#[from] std::io::Error),
}

/// The diagnostic port owns its connection budget separately from application traffic.
pub(crate) struct DiagnosticsServer {
    listener: IncomingConnections,
    endpoint: Arc<Endpoint>,
    active: TaskTracker,
}

struct Endpoint {
    node: String,
    observer: Arc<LocalExecutionObserver>,
}

impl DiagnosticsServer {
    pub(crate) fn new(
        listener: TcpListener,
        config: &DiagnosticListener,
        node: &str,
        observer: Arc<LocalExecutionObserver>,
    ) -> Self {
        Self {
            listener: IncomingConnections::new(ListenerSettings {
                socket: listener,
                limits: config.limits,
                body_idle_secs: default_body_idle_secs(),
            }),
            active: TaskTracker::new(),
            endpoint: Arc::new(Endpoint {
                node: node.to_owned(),
                observer,
            }),
        }
    }

    /// Serve until cancelled, then join accepted connections.
    pub(crate) async fn run(&self, stop: CancellationToken) -> Result<(), DiagnosticsError> {
        let _cancel = stop.clone().drop_guard();
        let addr = self.listener.local_addr()?;
        tracing::info!(%addr, "admin/metrics listening");
        self.listener
            .listen(&stop, |connection| {
                let endpoint = self.endpoint.clone();
                let stop = stop.clone();
                self.active.spawn(async move {
                    let result = connection
                        .respond(stop, move |request, _| {
                            std::future::ready(Ok::<_, Infallible>(endpoint.respond(request)))
                        })
                        .await;
                    if let Err(error) = result {
                        tracing::debug!(%error, "diagnostic connection closed");
                    }
                });
            })
            .await;
        self.wait_for_shutdown().await;
        Ok(())
    }

    /// The supervisor can also join cleanup after a lost accept task.
    pub(crate) async fn wait_for_shutdown(&self) {
        self.active.close();
        self.active.wait().await;
    }
}

impl Endpoint {
    fn respond(&self, request: Request<Incoming>) -> Response<AdminBody> {
        match (request.method(), request.uri().path()) {
            (&Method::GET, "/healthz") => json(StatusCode::OK, serde_json::json!({"status":"ok"})),
            (&Method::GET, "/metrics") => plain(
                StatusCode::OK,
                prometheus::render(&self.node, self.observer.snapshot()),
            ),
            _ => json(
                StatusCode::NOT_FOUND,
                serde_json::json!({"error":"not found"}),
            ),
        }
    }
}

#[cfg(test)]
mod tests;
