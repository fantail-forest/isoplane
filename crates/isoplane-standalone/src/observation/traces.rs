//! A sampled trace reaches the exporter in one batch, after its last
//! local span ends. A rejected trace never reappears as an orphan child.
mod delivery;
use delivery::TraceDelivery;

use std::collections::HashMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use opentelemetry::trace::{Span as _, TraceContextExt, TraceId};
use opentelemetry::Context;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanExporter, SpanProcessor};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Per-process bounds for buffering and queuing complete traces.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TraceLimits {
    /// Maximum simultaneously tracked traces; additional traces are discarded.
    pub active_traces: NonZeroUsize,
    /// Maximum ended spans retained per trace; exceeding it discards that trace.
    pub spans_per_trace: NonZeroUsize,
    /// Maximum complete traces waiting for transport; admission is all or nothing.
    pub queued_traces: NonZeroUsize,
    /// Deadline for an explicit flush to await queued complete traces.
    pub flush_timeout_ms: NonZeroU64,
}

impl TraceLimits {
    pub(crate) fn flush_timeout(&self) -> Duration {
        Duration::from_millis(self.flush_timeout_ms.get())
    }
}

impl Default for TraceLimits {
    fn default() -> Self {
        Self {
            active_traces: NonZeroUsize::new(1024).expect("1024 is nonzero"),
            spans_per_trace: NonZeroUsize::new(4096).expect("4096 is nonzero"),
            queued_traces: NonZeroUsize::new(64).expect("64 is nonzero"),
            flush_timeout_ms: NonZeroU64::new(5000).expect("5000 is nonzero"),
        }
    }
}

#[derive(Debug)]
struct Trace {
    active: usize,
    spans: Option<Vec<SpanData>>,
}

impl Trace {
    fn end(&mut self, span: SpanData, limit: usize) {
        self.active -= 1;
        if let Some(spans) = &mut self.spans {
            if spans.len() < limit {
                spans.push(span);
            } else {
                self.spans = None;
                tracing::debug!(event = "trace_dropped", reason = "span_limit");
            }
        }
    }
}

#[derive(Debug)]
struct Recording {
    active: HashMap<TraceId, Trace>,
    output: TraceDelivery,
}

/// Taking the recording seals intake and discards unfinished traces under
/// the same lock as the last-span handoff. All export waits happen outside.
#[derive(Debug)]
pub(super) struct TraceProcessor {
    recording: Mutex<Option<Recording>>,
    limits: TraceLimits,
}

impl TraceProcessor {
    pub(super) fn new(
        exporter: impl SpanExporter + 'static,
        limits: TraceLimits,
    ) -> std::io::Result<Self> {
        let output = TraceDelivery::start(exporter, limits.queued_traces)?;
        Ok(Self {
            recording: Mutex::new(Some(Recording {
                active: HashMap::new(),
                output,
            })),
            limits,
        })
    }
}

impl SpanProcessor for TraceProcessor {
    fn on_start(&self, span: &mut Span, context: &Context) {
        if !span.span_context().is_sampled() {
            return;
        }
        let mut guard = self.recording.lock();
        let Some(recording) = guard.as_mut() else {
            return;
        };
        let id = span.span_context().trace_id();
        if let Some(trace) = recording.active.get_mut(&id) {
            trace.active = trace.active.saturating_add(1);
            return;
        }
        let parent = context.span();
        if parent.span_context().is_valid() && !parent.span_context().is_remote() {
            return;
        }
        if recording.active.len() >= self.limits.active_traces.get() {
            tracing::debug!(event = "trace_dropped", reason = "active_trace_limit");
            return;
        }
        recording.active.insert(
            id,
            Trace {
                active: 1,
                spans: Some(Vec::new()),
            },
        );
    }

    fn on_end(&self, span: SpanData) {
        if !span.span_context.is_sampled() {
            return;
        }
        let mut guard = self.recording.lock();
        let Some(recording) = guard.as_mut() else {
            return;
        };
        let id = span.span_context.trace_id();
        let Some(trace) = recording.active.get_mut(&id) else {
            return;
        };
        trace.end(span, self.limits.spans_per_trace.get());
        if trace.active == 0 {
            if let Some(spans) = recording.active.remove(&id).and_then(|trace| trace.spans) {
                recording.output.offer(spans);
            }
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        let barrier = {
            let guard = self.recording.lock();
            let Some(recording) = guard.as_ref() else {
                return Ok(());
            };
            recording.output.barrier()?
        };
        barrier.wait(self.limits.flush_timeout())
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let Some(Recording { output, .. }) = self.recording.lock().take() else {
            return Ok(());
        };
        output.finish().wait(timeout)
    }
}

#[cfg(test)]
mod tests;
