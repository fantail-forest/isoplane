use super::*;
use opentelemetry::trace::{Tracer as _, TracerProvider as _};
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::sync::{mpsc, Arc};

#[derive(Clone, Debug, Default)]
struct Collected(Arc<Mutex<Vec<Vec<SpanData>>>>);

impl SpanExporter for Collected {
    async fn export(&self, spans: Vec<SpanData>) -> OTelSdkResult {
        self.0.lock().push(spans);
        Ok(())
    }
}

fn provider(exporter: impl SpanExporter + 'static, limits: TraceLimits) -> SdkTracerProvider {
    SdkTracerProvider::builder()
        .with_span_processor(TraceProcessor::new(exporter, limits).expect("export thread"))
        .build()
}

fn complete(tracer: &opentelemetry_sdk::trace::Tracer, name: &'static str) {
    let root = Context::new().with_span(tracer.start_with_context(name, &Context::new()));
    tracer.start_with_context("stage", &root).end();
    root.span().end();
}

#[test]
fn a_flush_never_sends_an_unfinished_trace() {
    let collected = Collected::default();
    let provider = provider(collected.clone(), TraceLimits::default());
    let tracer = provider.tracer("test");
    let root = Context::new().with_span(tracer.start_with_context("request", &Context::new()));
    tracer.start_with_context("stage", &root).end();
    provider.force_flush().expect("flush barrier");
    assert!(
        collected.0.lock().is_empty(),
        "an ended child must not escape its unfinished trace"
    );
    root.span().end();
    provider.force_flush().expect("complete flush");
    let batches = collected.0.lock();
    assert_eq!(
        batches.len(),
        1,
        "one complete trace must be one export unit"
    );
    assert_eq!(
        batches[0].len(),
        2,
        "the root and child must travel together"
    );
    drop(batches);
    provider.shutdown().expect("shutdown");
}

#[test]
fn shutdown_discards_unfinished_traces() {
    let collected = Collected::default();
    let provider = provider(collected.clone(), TraceLimits::default());
    let tracer = provider.tracer("test");
    let root = Context::new().with_span(tracer.start_with_context("request", &Context::new()));
    tracer.start_with_context("stage", &root).end();
    provider.shutdown().expect("shutdown");
    root.span().end();
    assert!(
        collected.0.lock().is_empty(),
        "shutdown must discard the entire unfinished trace"
    );
}

#[test]
fn a_span_limit_discards_the_whole_trace_and_allows_the_next_one() {
    let collected = Collected::default();
    let provider = provider(
        collected.clone(),
        TraceLimits {
            spans_per_trace: NonZeroUsize::new(1).unwrap(),
            ..Default::default()
        },
    );
    let tracer = provider.tracer("test");
    complete(&tracer, "too-large");
    tracer.start_with_context("fits", &Context::new()).end();
    provider.shutdown().expect("shutdown");
    let batches = collected.0.lock();
    assert_eq!(
        batches.len(),
        1,
        "an oversized trace must not poison later traces"
    );
    assert_eq!(
        batches[0].len(),
        1,
        "no fragment of the oversized trace may escape"
    );
    assert_eq!(
        batches[0][0].name, "fits",
        "only the admitted whole trace may export"
    );
}

#[test]
fn an_active_trace_limit_discards_additional_roots_and_their_children() {
    let collected = Collected::default();
    let provider = provider(
        collected.clone(),
        TraceLimits {
            active_traces: NonZeroUsize::new(1).unwrap(),
            ..Default::default()
        },
    );
    let tracer = provider.tracer("test");
    let held = tracer.start_with_context("admitted", &Context::new());
    complete(&tracer, "refused");
    drop(held);
    provider.shutdown().expect("shutdown");
    let batches = collected.0.lock();
    assert_eq!(
        batches.len(),
        1,
        "capacity refusal must discard the additional whole trace"
    );
    assert_eq!(
        batches[0].len(),
        1,
        "children of a refused root must not be exported independently"
    );
    assert_eq!(
        batches[0][0].name, "admitted",
        "the original trace must retain its reservation"
    );
}

#[derive(Debug)]
struct PausedExporter {
    collected: Collected,
    entered: mpsc::SyncSender<()>,
    resume: Mutex<Option<mpsc::Receiver<OTelSdkResult>>>,
}

impl SpanExporter for PausedExporter {
    async fn export(&self, spans: Vec<SpanData>) -> OTelSdkResult {
        if let Some(resume) = self.resume.lock().take() {
            self.entered.send(()).expect("test waits for transport");
            resume.recv().expect("test releases transport")?;
        }
        self.collected.0.lock().push(spans);
        Ok(())
    }
}

#[test]
fn a_full_export_queue_discards_whole_traces() {
    let collected = Collected::default();
    let (entered, waiting) = mpsc::sync_channel(1);
    let (resume, resumed) = mpsc::sync_channel(1);
    let provider = provider(
        PausedExporter {
            collected: collected.clone(),
            entered,
            resume: Mutex::new(Some(resumed)),
        },
        TraceLimits {
            queued_traces: NonZeroUsize::new(1).unwrap(),
            ..Default::default()
        },
    );
    let tracer = provider.tracer("test");
    complete(&tracer, "transporting");
    waiting
        .recv_timeout(Duration::from_secs(10))
        .expect("transport must start without hanging");
    complete(&tracer, "queued");
    complete(&tracer, "refused");
    resume.send(Ok(())).expect("release transport");
    provider.shutdown().expect("shutdown");
    let batches = collected.0.lock();
    assert_eq!(
        batches.len(),
        2,
        "only the transporting and queued traces may export"
    );
    assert!(
        batches.iter().all(|batch| batch.len() == 2),
        "queue pressure must never truncate a trace"
    );
    assert!(
        batches.iter().flatten().all(|span| span.name != "refused"),
        "the refused trace must be discarded in full"
    );
}

#[test]
fn a_stalled_exporter_does_not_make_flush_wait_indefinitely() {
    for outcome in [
        Ok(()),
        Err(OTelSdkError::InternalFailure("rejected batch".into())),
    ] {
        let (entered, waiting) = mpsc::sync_channel(1);
        let (resume, resumed) = mpsc::sync_channel(1);
        let provider = provider(
            PausedExporter {
                collected: Collected::default(),
                entered,
                resume: Mutex::new(Some(resumed)),
            },
            TraceLimits {
                flush_timeout_ms: NonZeroU64::new(1).unwrap(),
                ..Default::default()
            },
        );
        complete(&provider.tracer("test"), "blocked-transport");
        waiting
            .recv_timeout(Duration::from_secs(10))
            .expect("transport must reach its controlled barrier");
        let result = provider.force_flush();
        let rejected = outcome.is_err();
        resume
            .send(outcome)
            .expect("release transport before any assertion");
        if rejected {
            complete(&provider.tracer("test"), "next-success");
            assert!(
                provider.shutdown().is_err(),
                "a timed-out flush cannot acknowledge a rejection or lose it on later success"
            );
        } else {
            provider.shutdown().expect("shutdown after release");
        }
        assert!(
            result.is_err(),
            "flush must fail while transport is held beyond its configured deadline"
        );
    }
}

#[test]
fn zero_trace_limits_are_rejected() {
    for name in [
        "active_traces",
        "spans_per_trace",
        "queued_traces",
        "flush_timeout_ms",
    ] {
        assert!(
            serde_json::from_value::<TraceLimits>(serde_json::json!({name: 0})).is_err(),
            "zero {name} must be refused during configuration parsing"
        );
    }
}
