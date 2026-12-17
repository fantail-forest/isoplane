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
use isoplane_ingress::http_server::{serve_http, ListenerLimits};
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
    listener: TcpListener,
    limits: ListenerLimits,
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
            listener,
            limits: config.limits,
            active: TaskTracker::new(),
            endpoint: Arc::new(Endpoint {
                node: node.to_owned(),
                observer,
            }),
        }
    }

    /// Lets the supervisor join transports even if the accept task unwinds.
    pub(crate) fn connections(&self) -> TaskTracker {
        self.active.clone()
    }

    /// Serve until cancelled, then join accepted connections.
    pub(crate) async fn run(self, stop: CancellationToken) -> Result<(), DiagnosticsError> {
        let _cancel = stop.clone().drop_guard();
        let addr = self.listener.local_addr()?;
        tracing::info!(%addr, "admin/metrics listening");
        let endpoint = self.endpoint;
        serve_http(
            self.listener,
            self.limits,
            stop,
            self.active.clone(),
            move |request, _| {
                let response = endpoint.respond(request);
                std::future::ready(Ok::<_, Infallible>(response))
            },
        )
        .await;
        self.active.close();
        self.active.wait().await;
        Ok(())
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
