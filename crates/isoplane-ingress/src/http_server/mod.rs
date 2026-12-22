//! HTTP/1 ingress. All connections on the listener share one admission policy.
mod admission;
mod delivery;
mod headers;
mod listener;
mod routes;
mod trace;
mod transport;

pub use admission::AdmissionLimits;
pub use transport::{retry_accept, Connection, HttpTimeouts, IncomingConnections, ListenerLimits};

use std::num::NonZeroU32;
use std::sync::Arc;

use crate::metrics::IngressMetrics;
use admission::RequestAdmission;
use bytes::Bytes;
use delivery::{ClientReply, ResponseDelivery, ResponseFraming};
use http_body_util::combinators::UnsyncBoxBody;
use hyper::Response;
use isoplane_contracts::dispatch::{Cancellation, InvocationDispatcher, MatchDeadline};
use isoplane_contracts::identity::InvocationId;
use isoplane_contracts::observation::ExecutionObserver;
use isoplane_contracts::streams::{HttpHead, Upload};
use isoplane_providers::application_metadata_source::{RouteKey, RouteLookup};
use listener::RequestListener;
pub use routes::RoutePublisher;
use routes::Routing;
use tokio::net::TcpListener;
use trace::{RequestReports, RequestTrace};
use transport::{IncomingRequest, PendingFlush};

type Body = UnsyncBoxBody<Bytes, anyhow::Error>;

/// One owned exchange per validated head. The framing rule and selector
/// stay at ingress when the head and upload move to the dispatcher.
struct Exchange {
    trace: RequestTrace,
    selector: RouteKey,
    framing: ResponseFraming,
    id: InvocationId,
    head: HttpHead,
    upload: Upload,
    flush: PendingFlush,
    cancel: Cancellation,
    deadline: MatchDeadline,
}

/// Default maximum wait for the next frame of an application upload.
pub const fn default_body_idle_secs() -> NonZeroU32 {
    NonZeroU32::new(30).expect("30 is positive")
}

/// A failed listener is a process concern. Per-connection failures stay in transport.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// The server could not parse the request.
    #[error("malformed HTTP request")]
    Malformed,
    /// Body input made no progress within the configured interval.
    #[error("HTTP upload timed out")]
    UploadTimeout,
    /// The caller left before delivery completed.
    #[error("HTTP peer disconnected")]
    Disconnected,
    /// The listener is stopping intake.
    #[error("HTTP intake is closed")]
    Shutdown,
    /// The transport returned an I/O failure.
    #[error("HTTP transport failed: {0}")]
    Io(#[from] std::io::Error),
}

/// An already-bound application socket with its effective transport limits.
pub struct ListenerSettings {
    /// The host binds the address and transfers the listening socket.
    pub socket: TcpListener,
    /// Concurrent socket limit and header and write deadlines.
    pub limits: ListenerLimits,
    /// Maximum idle time in seconds while waiting for request body data.
    pub body_idle_secs: NonZeroU32,
}

/// HTTP entry point for a pre-bound listener or a host-supplied connection.
#[derive(Clone)]
pub struct HTTPServer {
    listener: Arc<RequestListener>,
    stop: Cancellation,
    connections: tokio_util::task::TaskTracker,
}

impl HTTPServer {
    /// Share one admission queue across all connections using this server.
    pub fn new(
        lookup: RouteLookup,
        dispatcher: Arc<dyn InvocationDispatcher>,
        metrics: Arc<IngressMetrics>,
        limits: AdmissionLimits,
        observer: Arc<dyn ExecutionObserver>,
    ) -> Self {
        let routing = Routing::fixed(lookup, dispatcher);
        Self::configured(routing, metrics, limits, observer)
    }

    /// Keep the connection pool, admission queue and metrics across project
    /// reloads. A single publisher installs each verified routing generation.
    pub fn reloadable(
        metrics: Arc<IngressMetrics>,
        limits: AdmissionLimits,
        observer: Arc<dyn ExecutionObserver>,
    ) -> (Self, RoutePublisher) {
        let (routing, publisher) = Routing::reloadable(metrics.clone());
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
        let admission = RequestAdmission::new(limits, metrics.clone(), stop.child_token());
        let delivery = ResponseDelivery::new(routing, admission, metrics.clone());
        let reports = Arc::new(RequestReports::new(observer, metrics));
        Self {
            listener: Arc::new(RequestListener::new(delivery, reports, stop.clone())),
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
        let listener = IncomingConnections::new(settings);
        let local = listener.local_addr()?;
        tracing::info!(addr = %local, "serving HTTP");
        let serving = listener.listen(&self.stop, |connection| {
            let server = self.clone();
            self.connections.spawn(async move {
                if let Err(error) = server.process(connection).await {
                    tracing::debug!(%error, "HTTP connection closed");
                }
            });
        });
        tokio::pin!(serving);
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                self.shutdown();
                serving.await;
            }
            () = &mut serving => {}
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

    async fn respond(&self, request: IncomingRequest) -> Result<Response<Body>, HttpError> {
        self.listener.handle(request).await.map(ClientReply::commit)
    }
}
