//! Local execution metrics, diagnostic logs and complete trace export.
//! Only fixed categories enter metrics. Request-specific data stays in
//! the tracing pipeline, which has separate collection and console filters.
mod events;
mod snapshot;
pub(crate) use snapshot::MetricsSnapshot;

use events::{EventTotals, Outcomes};
use isoplane_contracts::observation::{ExecutionEvent, ExecutionObserver, ObservationError};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

mod output;
#[cfg(test)]
use output::build;
#[cfg(any(test, feature = "test-util"))]
pub use output::init_with_limits;

mod diagnostics;
mod export;
mod traces;
pub use export::OtlpEndpoint;
pub(crate) use traces::TraceLimits;

/// Subscriber, observer or exporter failure.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("telemetry export exceeded the configured shutdown deadline")]
    ExportTimeout,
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
    Shutdown(output::ExportErrors),
}

#[cfg(test)]
mod export_tests;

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
                    import: isoplane_contracts::guest::imports::HostImport::LogEmit,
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
                        record.version.as_str(),
                        &record.module
                    ),
                    (
                        context.test_platform().tenant(),
                        &context.test_platform().revision().app,
                        context.test_platform().revision().version.as_str(),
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

#[derive(Default)]
struct ObserverSink {
    totals: EventTotals,
    output: Option<output::OperatorOutput>,
}

#[derive(Clone)]
enum Drain {
    Open,
    Complete(Result<(), output::ExportErrors>),
}

/// Buffers execution events and collects read-only measurements for scrapes.
pub struct LocalExecutionObserver {
    sources: std::sync::OnceLock<snapshot::Sources>,
    input: RwLock<Option<mpsc::SyncSender<ExecutionEvent>>>,
    dropped: AtomicU64,
    pending: Arc<AtomicU64>,
    sink: Arc<Mutex<ObserverSink>>,
    drained: tokio::sync::watch::Receiver<Drain>,
}

impl LocalExecutionObserver {
    pub fn new(limits: ExportLimits) -> Result<Self, TelemetryError> {
        let (sender, receiver) = mpsc::sync_channel(limits.events.get());
        let (complete, drained) = tokio::sync::watch::channel(Drain::Open);
        let sink = Arc::new(Mutex::new(ObserverSink::default()));
        let worker = sink.clone();
        let pending = Arc::new(AtomicU64::new(0));
        let unprocessed = pending.clone();
        std::thread::Builder::new()
            .name("isoplaned-observation".into())
            .spawn(move || {
                let mut outcomes = Outcomes::new(limits.recent_terminals.get());
                for event in receiver {
                    outcomes.add(event, &mut worker.lock().totals);
                    unprocessed.fetch_sub(1, Ordering::Release);
                }
                let output = worker.lock().output.take();
                let result = output.map_or(Ok(()), output::OperatorOutput::finish);
                complete.send_replace(Drain::Complete(result));
            })
            .map_err(TelemetryError::Observer)?;
        Ok(Self {
            sources: Default::default(),
            input: RwLock::new(Some(sender)),
            sink,
            dropped: AtomicU64::new(0),
            pending,
            drained,
        })
    }

    /// Construct the bounded worker before installing the process subscriber.
    /// If setup fails, dropping the sole sender releases the worker.
    pub fn for_server<W>(
        json: bool,
        writer: W,
        node: &str,
        logs: Option<&OtlpEndpoint>,
        traces: Option<&OtlpEndpoint>,
        limits: TraceLimits,
    ) -> Result<Self, TelemetryError>
    where
        W: for<'writer> tracing_subscriber::fmt::MakeWriter<'writer> + Send + Sync + 'static,
    {
        let observer = Self::new(ExportLimits::default())?;
        let output = output::init_with_limits(json, writer, node, logs, traces, limits)?;
        observer.sink.lock().output = Some(output);
        Ok(observer)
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

    /// Seal once. All callers observe the same terminal result. One deadline
    /// bounds draining events and finishing both exporters, even if a
    /// blocking collector outlives its caller.
    pub async fn flush(&self, deadline: Instant) -> Result<(), TelemetryError> {
        self.input.write().take();
        let mut drained = self.drained.clone();
        let result = tokio::time::timeout_at(
            deadline.into(),
            drained.wait_for(|state| matches!(state, Drain::Complete(_))),
        )
        .await;
        match result {
            Err(_) => match self.pending.load(Ordering::Acquire) {
                0 => Err(TelemetryError::ExportTimeout),
                unsent => Err(TelemetryError::Timeout { unsent }),
            },
            Ok(Ok(state)) => match &*state {
                Drain::Complete(result) => result.clone().map_err(TelemetryError::Shutdown),
                Drain::Open => Err(TelemetryError::Flush {
                    unsent: self.pending.load(Ordering::Acquire),
                }),
            },
            Ok(Err(_)) => Err(TelemetryError::Flush {
                unsent: self.pending.load(Ordering::Acquire),
            }),
        }
    }

    fn events(&self) -> EventTotals {
        let mut result = self.sink.lock().totals;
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
