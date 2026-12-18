//! Local execution metrics, diagnostic logs and complete trace export.
//! Only fixed categories enter metrics. Request-specific data stays in
//! the tracing pipeline, which has separate collection and console filters.
mod events;
mod snapshot;
pub use snapshot::MetricsSnapshot;

pub use events::EventTotals;
use events::Outcomes;
use isoplane_contracts::observation::{ExecutionEvent, ExecutionObserver, ObservationError};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use opentelemetry::trace::TracerProvider as _;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

mod complete_traces;
mod diagnostics;
mod export;
pub use complete_traces::TraceLimits;
pub use export::{EndpointError, OtlpEndpoint};

/// Subscriber, observer or exporter failure.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("telemetry export exceeded the configured shutdown deadline")]
    ExportTimeout,
    #[error("telemetry export worker stopped before reporting shutdown")]
    ExportStopped,
    #[error("cannot start telemetry shutdown: {0}")]
    ExportWorker(std::io::Error),
    #[error("execution event flush timed out with {unsent} unprocessed")]
    Timeout { unsent: u64 },
    #[error("execution event processing stopped before flush with {unsent} unprocessed")]
    Flush { unsent: u64 },
    #[error("server metrics have already been attached")]
    AlreadyAttached,
    #[error("cannot start the observation worker: {0}")]
    Observer(std::io::Error),
    #[error("could not start trace exporter thread: {0}")]
    TraceThread(#[from] std::io::Error),
    #[error("could not construct OTLP exporter: {0}")]
    Exporter(#[from] opentelemetry_otlp::ExporterBuildError),
    #[error("could not install tracing subscriber: {0}")]
    Subscriber(#[from] tracing::subscriber::SetGlobalDefaultError),
    #[error("could not flush or stop OTLP export: {0:?}")]
    Shutdown(Vec<opentelemetry_sdk::error::OTelSdkError>),
}

/// Owns shutdown of the optional batch exporters.
pub struct ExportSession {
    provider: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
    trace_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
}

impl ExportSession {
    /// A blocking OTLP client must not extend the process shutdown deadline.
    /// A dedicated thread avoids an implicit unbounded join on runtime drop.
    pub(crate) async fn finish(self, timeout: std::time::Duration) -> Result<(), TelemetryError> {
        let (result, wait) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("isoplaned-final-export".into())
            .spawn(move || {
                if result.send(self.shutdown()).is_err() {
                    tracing::debug!("export completed after the supervisor deadline");
                }
            })
            .map_err(TelemetryError::ExportWorker)?;
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| TelemetryError::ExportTimeout)?
            .map_err(|_| TelemetryError::ExportStopped)?
    }

    /// Flushes queued events and stops the exporter. Call outside an async reactor.
    pub fn shutdown(self) -> Result<(), TelemetryError> {
        let mut errors = Vec::new();
        if let Some(provider) = self.provider {
            // Force-flush preserves export errors; batch shutdown only acknowledges worker exit.
            errors.extend(
                [provider.force_flush(), provider.shutdown()]
                    .into_iter()
                    .filter_map(Result::err),
            );
        }
        if let Some(provider) = self.trace_provider {
            errors.extend(
                [provider.force_flush(), provider.shutdown()]
                    .into_iter()
                    .filter_map(Result::err),
            );
        }
        if !errors.is_empty() {
            return Err(TelemetryError::Shutdown(errors));
        }
        Ok(())
    }
}

/// Installs diagnostic output through `writer` and optional OTLP exporters, with
/// operator-supplied bounds on complete-trace buffering.
/// Construction uses a blocking HTTP client; call outside an async reactor.
pub fn init_with_limits<W>(
    json: bool,
    writer: W,
    node: &str,
    endpoint: Option<&OtlpEndpoint>,
    traces_endpoint: Option<&OtlpEndpoint>,
    limits: TraceLimits,
) -> Result<ExportSession, TelemetryError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "info,isoplane_standalone=debug,isoplaned=debug,isoplane_ingress=debug",
        )
    });
    let (logging, subscriber) = build_with_limits(
        json,
        writer,
        node,
        endpoint,
        traces_endpoint,
        filter,
        limits,
    )?;
    if let Err(error) = tracing::dispatcher::set_global_default(subscriber) {
        if let Err(cleanup) = logging.shutdown() {
            eprintln!("telemetry setup cleanup failed: {cleanup}");
        }
        return Err(error.into());
    }
    Ok(logging)
}

fn build_with_limits<W>(
    json: bool,
    writer: W,
    node: &str,
    endpoint: Option<&OtlpEndpoint>,
    traces_endpoint: Option<&OtlpEndpoint>,
    filter: tracing_subscriber::EnvFilter,
    limits: TraceLimits,
) -> Result<(ExportSession, tracing::Dispatch), TelemetryError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let safe = tracing_subscriber::filter::filter_fn(diagnostics::contains_no_collector_payload);
    let text = if json {
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_writer(writer)
            .with_filter(safe)
            .with_filter(filter)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer()
            .with_writer(writer)
            .with_filter(safe)
            .with_filter(filter)
            .boxed()
    };
    let resource = export::resource(node);
    let provider = endpoint
        .map(|endpoint| export::provider(resource.clone(), endpoint))
        .transpose()?;
    let events = provider.as_ref().map(|provider| {
        opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(provider)
            .with_filter(
                tracing_subscriber::filter::Targets::new()
                    .with_target(
                        isoplane_contracts::observation::COMPLETION_TARGET,
                        tracing::Level::INFO,
                    )
                    .with_target(
                        isoplane_contracts::observation::TRANSITION_TARGET,
                        tracing::Level::INFO,
                    ),
            )
    });
    let trace_provider = traces_endpoint
        .map(|endpoint| export::trace_provider(resource.clone(), endpoint, limits))
        .transpose()?;
    let traces = trace_provider.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("isoplaned"))
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.is_span() && metadata.target().starts_with("isoplane")
            }))
    });
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::registry()
            .with(text)
            .with(events)
            .with(traces)
            .with(diagnostics::CollectorDiagnostics.with_filter(
                tracing_subscriber::filter::filter_fn(|metadata| {
                    !diagnostics::contains_no_collector_payload(metadata)
                }),
            )),
    );
    Ok((
        ExportSession {
            provider,
            trace_provider,
        },
        subscriber,
    ))
}

#[cfg(test)]
mod export_tests;

#[cfg(test)]
fn build<W>(
    json: bool,
    writer: W,
    node: &str,
    endpoint: Option<&OtlpEndpoint>,
    traces_endpoint: Option<&OtlpEndpoint>,
    filter: tracing_subscriber::EnvFilter,
) -> Result<(ExportSession, tracing::Dispatch), TelemetryError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    build_with_limits(
        json,
        writer,
        node,
        endpoint,
        traces_endpoint,
        filter,
        TraceLimits::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::build;
    use isoplane_execution::execution_engine::testing::LivePlatform;
    use isoplane_harness::logging::LogCapture;
    use isoplane_sandbox::wasm_sandbox::testing::{GuestImport, PlatformServices};
    use std::sync::Arc;

    #[test]
    fn text_and_json_output_preserve_host_attribution_and_guest_text() {
        let payload = r#"{"tenant":"forged","app":"forged","level":0,"dispatch":999}"#;
        for json in [false, true] {
            let capture = LogCapture::default();
            let (logging, dispatch) = build(
                json,
                capture.clone(),
                "output-test",
                None,
                None,
                "info".parse().unwrap(),
            )
            .expect("diagnostic subscriber");
            let context = Arc::new(isoplane_harness::fakes::instance_ctx(
                isoplane_contracts::identity::InstanceId::issue().unwrap(),
                Default::default(),
            ));
            context.begin_dispatch(400, 42);
            tracing::dispatcher::with_default(&dispatch, || {
                let mut bindings = LivePlatform::new(context.clone());
                bindings.call_sync(GuestImport {
                    import: "log_emit",
                    payload: payload.as_bytes(),
                    scalars: [3, 0, 0],
                });
            });
            let output = capture.output();
            assert!(
                output.contains("guest log"),
                "the actual host import must emit output: {output}"
            );
            if json {
                let records = capture.records();
                assert_eq!(records.len(), 1);
                let record = &records[0];
                assert_eq!(
                    (
                        record.tenant.as_str(),
                        &record.app,
                        &record.version,
                        &record.module
                    ),
                    (
                        context.test_platform().tenant(),
                        &context.test_platform().revision().app,
                        &context.test_platform().revision().version,
                        &context.test_platform().revision().to_string()
                    )
                );
                assert_eq!(record.instance, context.instance().to_string());
                assert_eq!((record.dispatch, record.at_ms, record.level), (42, 400, 3));
                assert_eq!(record.fields, payload, "guest JSON remains untrusted text");
            } else {
                assert!(
                    output.contains(payload),
                    "plain output must preserve guest text: {output}"
                );
                assert!(
                    output.contains(context.test_platform().tenant())
                        && output.contains(&context.test_platform().revision().to_string())
                        && output.contains(&context.instance().to_string()),
                    "plain output must attribute the real host owner: {output}"
                );
            }
            logging.shutdown().expect("subscriber shutdown");
        }
    }
}

/// Bounded independently from the listener and operation queues.
#[derive(Clone, Copy)]
pub struct ExportLimits {
    pub events: std::num::NonZeroUsize,
    pub recent_terminals: std::num::NonZeroUsize,
}

impl Default for ExportLimits {
    fn default() -> Self {
        Self {
            events: std::num::NonZeroUsize::new(4096).expect("4096 is positive"),
            recent_terminals: std::num::NonZeroUsize::new(8192).expect("8192 is positive"),
        }
    }
}

/// Buffers execution events and collects read-only measurements for scrapes.
pub struct LocalExecutionObserver {
    sources: std::sync::OnceLock<snapshot::Sources>,
    input: RwLock<Option<mpsc::SyncSender<ExecutionEvent>>>,
    dropped: AtomicU64,
    pending: Arc<AtomicU64>,
    totals: Arc<Mutex<EventTotals>>,
    drained: tokio::sync::watch::Receiver<bool>,
}

impl LocalExecutionObserver {
    pub fn new(limits: ExportLimits) -> Result<Self, TelemetryError> {
        let (sender, receiver) = mpsc::sync_channel(limits.events.get());
        let (complete, drained) = tokio::sync::watch::channel(false);
        let totals = Arc::new(Mutex::new(EventTotals::default()));
        let worker = totals.clone();
        let pending = Arc::new(AtomicU64::new(0));
        let unprocessed = pending.clone();
        std::thread::Builder::new()
            .name("isoplaned-observation".into())
            .spawn(move || {
                let mut outcomes = Outcomes::new(limits.recent_terminals.get());
                for event in receiver {
                    outcomes.add(event, &mut worker.lock());
                    unprocessed.fetch_sub(1, Ordering::Release);
                }
                complete.send_replace(true);
            })
            .map_err(TelemetryError::Observer)?;
        Ok(Self {
            sources: Default::default(),
            input: RwLock::new(Some(sender)),
            totals,
            dropped: AtomicU64::new(0),
            pending,
            drained,
        })
    }

    fn enqueue(&self, event: ExecutionEvent) -> Result<(), ObservationError> {
        // The only writer seals intake. A concurrent seal wins over Full.
        let input = self.input.try_read().ok_or(ObservationError::Closed)?;
        let sender = input.as_ref().ok_or(ObservationError::Closed)?;
        // Count before publishing. The consumer may finish before try_send returns.
        self.pending.fetch_add(1, Ordering::Release);
        sender.try_send(event).map_err(|error| {
            self.pending.fetch_sub(1, Ordering::Release);
            match error {
                mpsc::TrySendError::Full(_) => ObservationError::Full,
                mpsc::TrySendError::Disconnected(_) => ObservationError::Closed,
            }
        })
    }

    /// Called after execution joins and before shutting down the exporters.
    /// A timeout never opens intake or removes events from a later flush.
    pub async fn flush(&self, deadline: Instant) -> Result<(), TelemetryError> {
        self.input.write().take();
        let mut drained = self.drained.clone();
        tokio::time::timeout_at(deadline.into(), drained.wait_for(|done| *done))
            .await
            .map_err(|_| TelemetryError::Timeout {
                unsent: self.pending.load(Ordering::Acquire),
            })?
            .map_err(|_| TelemetryError::Flush {
                unsent: self.pending.load(Ordering::Acquire),
            })?;
        Ok(())
    }

    fn events(&self) -> EventTotals {
        let mut result = *self.totals.lock();
        result.dropped = self.dropped.load(Ordering::Relaxed);
        result
    }
}

impl ExecutionObserver for LocalExecutionObserver {
    fn try_record(&self, event: ExecutionEvent) -> Result<(), ObservationError> {
        self.enqueue(event).inspect_err(|_| {
            self.dropped
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                    old.checked_add(1)
                })
                .unwrap_or(u64::MAX);
        })
    }
}

#[cfg(test)]
mod intake_tests;
