//! HTTP/1 ingress. All connections on the listener share one admission policy.
mod admission;
mod delivery;
mod headers;
mod listener;
mod reply;
mod trace;
mod transport;

pub use admission::AdmissionLimits;
pub use transport::{
    retry_accept, serve_http, Connection, HttpTimeouts, IncomingConnections, ListenerLimits,
};

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

pub use crate::application_router::RoutePublisher;
use crate::application_router::{ApplicationRouter, Routing};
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
use listener::{ListenerState, RequestListener};
use tokio::net::TcpListener;

type Body = UnsyncBoxBody<Bytes, anyhow::Error>;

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
    #[error("malformed HTTP request")]
    Malformed,
    #[error("HTTP upload timed out")]
    UploadTimeout,
    #[error("HTTP peer disconnected")]
    Disconnected,
    #[error("HTTP intake is closed")]
    Shutdown,
    #[error("HTTP transport failed: {0}")]
    Io(#[from] std::io::Error),
}

/// An already-bound application socket with its effective transport limits.
pub struct ListenerSettings {
    pub socket: TcpListener,
    pub limits: ListenerLimits,
    pub body_idle_secs: NonZeroU32,
}

/// HTTP entry point for a pre-bound listener or a host-supplied connection.
#[derive(Clone)]
pub struct HTTPServer {
    listener: Arc<ListenerState>,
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
    ) -> Self {
        let routing = Routing::Fixed(Arc::new(ApplicationRouter::new(lookup, dispatcher)));
        Self::configured(routing, metrics, limits, observer)
    }

    /// Keep the connection pool, admission queue and metrics across project
    /// reloads. A single publisher installs each verified routing generation.
    pub fn reloadable(
        metrics: Arc<IngressMetrics>,
        limits: AdmissionLimits,
        observer: Arc<dyn ExecutionObserver>,
    ) -> (Self, RoutePublisher) {
        let (routing, publisher) = Routing::reloadable();
        (
            Self::configured(routing, metrics, limits, observer),
            publisher,
        )
    }

    fn configured(
        routing: Routing,
        metrics: Arc<IngressMetrics>,
        limits: AdmissionLimits,
        observer: Arc<dyn ExecutionObserver>,
    ) -> Self {
        let stop = Cancellation::new();
        let admission = RequestAdmission::new(limits, metrics.clone(), stop.clone());
        let delivery = ResponseDelivery::new(routing, admission, metrics.clone());
        Self {
            listener: Arc::new(ListenerState::new(delivery, observer, metrics)),
            stop,
            connections: tokio_util::task::TaskTracker::new(),
        }
    }

    /// Stops HTTP admission and cancels accepted HTTP transports.
    /// This does not wait for guest activation or other host work to settle.
    pub fn shutdown(&self) {
        self.stop.cancel();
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
        &self,
        settings: ListenerSettings,
        stop: Cancellation,
    ) -> Result<(), HttpError> {
        if self.stop.is_cancelled() && !stop.is_cancelled() {
            return Err(HttpError::Shutdown);
        }
        let _http_stop = self.stop.clone().drop_guard();
        let local = settings.socket.local_addr()?;
        tracing::info!(addr = %local, "serving HTTP");
        let serving = IncomingConnections::new(settings).listen(
            self.stop.clone(),
            self.connections.clone(),
            move |connection| {
                let server = self.clone();
                async move { server.process(connection).await }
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

    /// Serve a host-supplied connection on this listener's shared admission
    /// policy. The caller drives the future and can drop it to disconnect.
    pub async fn serve(&self, connection: Connection) -> Result<(), HttpError> {
        let _active = self.connections.token();
        self.process(connection).await
    }

    async fn process(&self, connection: Connection) -> Result<(), HttpError> {
        connection
            .serve(self.stop.clone(), |request| self.respond(request))
            .await
    }

    async fn respond(&self, req: Request<Incoming>) -> Result<Response<Body>, HttpError> {
        let (listener, head, upload) = RequestListener::receive(&self.listener, &self.stop, req)?;
        Ok(listener.handle(head, upload).await?.commit())
    }
}
