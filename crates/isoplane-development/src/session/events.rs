use parking_lot::RwLock;
use std::sync::Arc;

use tracing::{field::Visit, Event, Metadata, Subscriber};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;

/// What a local session tells its managed owner.
pub enum SessionEvent {
    /// The application serves requests at `url`.
    Ready { app: String, url: String },
    /// A reloaded application replaced the one serving at `url`.
    Reloaded { app: String, url: String },
    /// The application left its debugger and continues at `url`.
    DebuggerDetached { app: String, url: String },
    /// The application that will continue without the debugger is prepared.
    DebuggerDetachPrepared,
    /// The application that would continue without the debugger could not be prepared.
    DebuggerDetachFailed { detail: String },
    /// A reload could not be prepared; the previous application keeps serving.
    ReloadFailed { detail: String },
    /// A line the application logged.
    ApplicationLog { level: u64, fields: String },
    /// A host log record the session's filter admitted, as one line.
    Diagnostic { text: String },
}

type Sink = Box<dyn Fn(SessionEvent) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Events {
    sink: Arc<RwLock<Option<Sink>>>,
}

/// This single owner revokes all retained emitters. Taking the writer
/// lock joins in-progress callbacks before the native context is released.
pub(crate) struct EventOutput(Events);

impl EventOutput {
    pub(crate) fn new(report: impl Fn(SessionEvent) + Send + Sync + 'static) -> Self {
        Self(Events {
            sink: Arc::new(RwLock::new(Some(Box::new(report)))),
        })
    }

    pub(crate) fn emitter(&self) -> &Events {
        &self.0
    }
}

impl Drop for EventOutput {
    fn drop(&mut self) {
        self.0.sink.write().take();
    }
}

impl Events {
    pub(crate) fn emit(&self, event: SessionEvent) {
        if let Some(report) = self.sink.read().as_ref() {
            report(event);
        }
    }

    /// Delivers the records `filter` admits: the application's log lines as
    /// application logs, and every other record as a diagnostic line.
    pub(crate) fn subscriber(
        &self,
        filter: &str,
    ) -> Result<tracing::Dispatch, tracing_subscriber::filter::ParseError> {
        let filter = tracing_subscriber::EnvFilter::try_new(filter)?;
        let diagnostics = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(self.clone())
            .with_filter(filter_fn(|metadata| !application_log(metadata)));
        Ok(tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(filter)
                .with(ApplicationLogs(self.clone()).with_filter(filter_fn(application_log)))
                .with(diagnostics),
        ))
    }
}

fn application_log(metadata: &Metadata<'_>) -> bool {
    metadata.target() == isoplane_sandbox::wasm_sandbox::GUEST_LOG_TARGET
}

struct ApplicationLogs(Events);

impl<S: Subscriber> tracing_subscriber::Layer<S> for ApplicationLogs {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut line = GuestLine::default();
        event.record(&mut line);
        self.0.emit(SessionEvent::ApplicationLog {
            level: line.level,
            fields: line.fields,
        });
    }
}

/// The members of the host's record of a guest log line.
#[derive(Default)]
struct GuestLine {
    level: u64,
    fields: String,
}

impl Visit for GuestLine {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "level" {
            self.level = value;
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "fields" {
            self.fields = format!("{value:?}");
        }
    }
}

impl<'a> MakeWriter<'a> for Events {
    type Writer = DiagnosticLine<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        DiagnosticLine {
            events: self,
            text: Vec::new(),
        }
    }
}

/// One formatted record, delivered as a diagnostic once the formatter has written it.
pub(crate) struct DiagnosticLine<'a> {
    events: &'a Events,
    text: Vec<u8>,
}

impl std::io::Write for DiagnosticLine<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for DiagnosticLine<'_> {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.text).trim().to_string();
        self.events.emit(SessionEvent::Diagnostic { text });
    }
}

mod runtime;
pub(super) use runtime::observe;
