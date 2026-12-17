//! HTTP/1 ingress. All connections on the listener share one admission policy.
mod admission;
mod delivery;
mod headers;
mod listener;
mod reply;
mod trace;
mod transport;

pub use admission::AdmissionLimits;
pub use transport::{retry_accept, serve_http, HttpTimeouts, ListenerLimits};

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use crate::application_router::ApplicationRouter;
use crate::metrics::IngressMetrics;
use admission::RequestAdmission;
use bytes::Bytes;
use delivery::ResponseDelivery;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::Incoming;
use hyper::{Request, Response};
use isoplane_contracts::dispatch::Cancellation;
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::observation::ExecutionObserver;
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
use listener::RequestListener;
use tokio::net::TcpListener;

pub type Body = UnsyncBoxBody<Bytes, anyhow::Error>;

/// Default maximum wait for the next frame of an application upload.
pub const fn default_body_idle_secs() -> NonZeroU32 {
    NonZeroU32::new(30).expect("30 is positive")
}

#[derive(Clone)]
pub(crate) struct UploadDeadline {
    pub(crate) idle: Duration,
    pub(crate) expired: tokio_util::sync::CancellationToken,
}

/// A failed listener is a process concern. Per-connection failures stay in transport.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("HTTP peer disconnected")]
    Disconnected,
    #[error("HTTP intake is closed")]
    Shutdown,
    #[error("HTTP listener failed: {0}")]
    Io(#[from] std::io::Error),
}

/// An already-bound application socket with its effective transport limits.
pub struct ListenerSettings {
    pub socket: TcpListener,
    pub limits: ListenerLimits,
    pub body_idle_secs: NonZeroU32,
}

/// HTTP entry point for a pre-bound listener or a host-supplied connection.
pub struct HTTPServer {
    listener: RequestListener,
    stop: Cancellation,
    connections: tokio_util::task::TaskTracker,
}

impl HTTPServer {
    /// Share one admission queue across all connections using this server.
    pub fn new(
        lookup: Arc<dyn ApplicationMetadataSource>,
        dispatcher: Arc<dyn InvocationDispatcher>,
        metrics: Arc<IngressMetrics>,
        limits: AdmissionLimits,
        observer: Arc<dyn ExecutionObserver>,
    ) -> Arc<Self> {
        let stop = Cancellation::new();
        let admission = RequestAdmission::new(limits, metrics.clone(), stop.clone());
        let delivery = ResponseDelivery::new(
            ApplicationRouter::new(lookup, dispatcher),
            admission,
            metrics.clone(),
        );
        let listener = RequestListener::new(delivery, stop.clone(), observer, metrics);
        Arc::new(Self {
            listener,
            stop,
            connections: tokio_util::task::TaskTracker::new(),
        })
    }

    /// Stops HTTP admission and cancels accepted HTTP transports.
    /// This does not wait for guest activation or other host work to settle.
    pub fn shutdown(&self) {
        self.listener.close();
    }

    /// Joins tracked transport cleanup after the listener's serve future has ended.
    pub async fn wait_for_shutdown(&self) {
        self.connections.close();
        self.connections.wait().await;
    }

    /// Runs the listener until cancellation. A cancelled run also revokes
    /// uploads, response bodies and all accepted transports.
    pub async fn run(
        self: Arc<Self>,
        settings: ListenerSettings,
        stop: isoplane_contracts::dispatch::Cancellation,
    ) -> Result<(), HttpError> {
        if self.stop.is_cancelled() && !stop.is_cancelled() {
            return Err(HttpError::Shutdown);
        }
        let _http_stop = self.stop.clone().drop_guard();
        let ListenerSettings {
            socket,
            limits,
            body_idle_secs,
        } = settings;
        let local = socket.local_addr()?;
        tracing::info!(addr = %local, "serving HTTP");
        let server = self.clone();
        let serving = transport::serve_http(
            socket,
            limits,
            self.stop.clone(),
            self.connections.clone(),
            move |mut request, expired| {
                request.extensions_mut().insert(UploadDeadline {
                    idle: Duration::from_secs(body_idle_secs.get().into()),
                    expired,
                });
                server.clone().handle(request)
            },
        );
        tokio::pin!(serving);
        tokio::select! {
            biased;
            ()=stop.cancelled()=> {
                self.shutdown();
                serving.await;
            }
            ()=&mut serving=>{}
        }
        self.wait_for_shutdown().await;
        Ok(())
    }

    /// Handle one request on a connection supplied by the host.
    pub async fn handle(
        self: Arc<Self>,
        req: Request<Incoming>,
    ) -> Result<Response<Body>, HttpError> {
        Ok(self.listener.handle(req).await?.commit())
    }
}
