use hyper::StatusCode;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;

use isoplane_standalone::testing::{init_with_limits, OtlpEndpoint, TelemetryError};
use isoplane_test_support::{run_successfully, ChildTest};

#[path = "common/otlp.rs"]
mod otlp;
use otlp::{field, Collector};

// Like isoplaned, install a single global subscriber for the process lifetime.
// Concurrent subscriber registration can drop another subscriber's last
// logger while holding tracing's callsite lock. Logger cleanup emits an
// event, which takes the same lock and blocks every tracing worker.
fn with_daemon_subscriber(name: &'static str, exercise: impl std::future::Future<Output = ()>) {
    const COMPLETE: &str = "collector assertions completed";
    let child = ChildTest::new(name);
    if child.child_value().is_some() {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(exercise);
        println!("{COMPLETE}");
        return;
    }
    let output = run_successfully(child.command("otlp").env("RUST_LOG", "off"), name);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(COMPLETE),
        "{name} did not exercise the collector"
    );
}

#[test]
fn nested_stages_keep_their_dispatch_parent_across_worker_threads() {
    with_daemon_subscriber(
        "nested_stages_keep_their_dispatch_parent_across_worker_threads",
        export_parent_and_child(),
    );
}
async fn export_parent_and_child() {
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    let mut collector = Collector::<ExportTraceServiceRequest>::start(StatusCode::OK).await;
    let endpoint = collector.endpoint.parse::<OtlpEndpoint>().unwrap();
    let logging = tokio::task::spawn_blocking(move || {
        init_with_limits(
            true,
            std::io::sink,
            "trace-node",
            None,
            Some(&endpoint),
            Default::default(),
        )
        .unwrap()
    })
    .await
    .unwrap();
    let owner = tracing::info_span!(target: isoplane_contracts::observation::COMPLETION_TARGET, "dispatch", app = "todo", instance = tracing::field::Empty);
    std::thread::spawn(move || {
        owner.in_scope(|| {
            let _stage =
                tracing::info_span!(target: "isoplane_execution::execution_engine", "guest_slice")
                    .entered();
            tracing::info!(target: "isoplane_sdk", "guest payload must not become a trace event");
        });
        owner.record("instance", "instance-7");
    })
    .join()
    .unwrap();
    tokio::task::spawn_blocking(move || logging.shutdown())
        .await
        .unwrap()
        .unwrap();
    let payload = collector.receive().await;
    let spans: Vec<_> = payload
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .flat_map(|scope| &scope.spans)
        .collect();
    assert_eq!(
        spans.len(),
        2,
        "the dispatch and its guest slice must both reach OTLP"
    );
    let parent = spans.iter().find(|span| span.name == "dispatch").unwrap();
    let child = spans
        .iter()
        .find(|span| span.name == "guest_slice")
        .unwrap();
    assert_eq!(
        child.parent_span_id, parent.span_id,
        "a resumed stage must keep its dispatch parent"
    );
    assert_eq!(
        child.trace_id, parent.trace_id,
        "moving workers must not split the request trace"
    );
    assert_eq!(
        field(&parent.attributes, "instance"),
        &Value::StringValue("instance-7".into()),
        "late instance attribution must be exported"
    );
    assert!(
        spans.iter().all(|span| span.events.is_empty()),
        "guest events must not become host trace events"
    );
}

#[test]
fn dispatch_fields_reach_otlp_when_the_diagnostic_log_filter_is_off() {
    with_daemon_subscriber(
        "dispatch_fields_reach_otlp_when_the_diagnostic_log_filter_is_off",
        export_completion(),
    );
}
async fn export_completion() {
    let capture = isoplane_harness::logging::LogCapture::default();
    let writer = capture.clone();
    let mut collector = Collector::<ExportLogsServiceRequest>::start(StatusCode::OK).await;
    let endpoint = collector.endpoint.parse::<OtlpEndpoint>().unwrap();
    let logging = tokio::task::spawn_blocking(move || {
        init_with_limits(
            true,
            writer,
            "export-node",
            Some(&endpoint),
            None,
            Default::default(),
        )
        .unwrap()
    })
    .await
    .unwrap();
    tracing::info!(target: isoplane_contracts::observation::COMPLETION_TARGET, event = "dispatch_completed",
            tenant = "tenant-a", app = "app-a", version = "v7", occupancy_ns = 33_u64,
            occupancy_complete = false, dispatch_token = u64::MAX, "dispatch completed");
    tracing::error!(target: "unrelated", "this diagnostic must not enter the dispatch exporter");
    assert!(
        capture.output().is_empty(),
        "the diagnostic filter must remain independently effective"
    );
    tokio::task::spawn_blocking(move || logging.shutdown())
        .await
        .unwrap()
        .unwrap();
    let payload = collector.receive().await;
    assert_eq!(
        payload.resource_logs.len(),
        1,
        "one node resource must attribute the exported batch"
    );
    let resource = &payload.resource_logs[0];
    assert_eq!(
        field(
            &resource.resource.as_ref().unwrap().attributes,
            "isoplane.node"
        ),
        &Value::StringValue("export-node".into()),
        "the node attribution must cross OTLP"
    );
    let records: Vec<_> = resource
        .scope_logs
        .iter()
        .flat_map(|scope| &scope.log_records)
        .collect();
    assert_eq!(
        records.len(),
        1,
        "only the structured dispatch event must be exported"
    );
    let attributes = &records[0].attributes;
    assert_eq!(
        field(attributes, "occupancy_ns"),
        &Value::IntValue(33),
        "occupancy usage must remain a numeric field"
    );
    assert_eq!(
        field(attributes, "occupancy_complete"),
        &Value::BoolValue(false),
        "incomplete occupancy evidence must not become complete in transit"
    );
    assert_eq!(
        field(attributes, "dispatch_token"),
        &Value::StringValue(u64::MAX.to_string()),
        "unsigned values beyond OTLP int64 must preserve every digit"
    );
    assert_eq!(
        field(attributes, "tenant"),
        &Value::StringValue("tenant-a".into()),
        "tenant identity must survive export"
    );
}

#[test]
fn a_refused_final_batch_is_reported_as_export_failure() {
    with_daemon_subscriber(
        "a_refused_final_batch_is_reported_as_export_failure",
        refuse_batch(),
    );
}
async fn refuse_batch() {
    let mut collector = Collector::<ExportLogsServiceRequest>::start(StatusCode::BAD_REQUEST).await;
    let endpoint = collector.endpoint.parse::<OtlpEndpoint>().unwrap();
    let observer = tokio::task::spawn_blocking(move || {
        isoplane_standalone::testing::LocalExecutionObserver::for_server(
            true,
            std::io::sink,
            "export-node",
            Some(&endpoint),
            None,
            Default::default(),
        )
        .unwrap()
    })
    .await
    .unwrap();
    tracing::warn!(target: isoplane_contracts::observation::COMPLETION_TARGET, event = "dispatch_rejected", tenant = "tenant-a");
    let result = observer
        .flush(std::time::Instant::now() + std::time::Duration::from_secs(10))
        .await;
    let payload = collector.receive().await;
    assert!(
        matches!(result, Err(TelemetryError::Shutdown(_))),
        "a collector rejection must not be reported as successful final export: {result:?}"
    );
    assert!(
        !payload.resource_logs.is_empty(),
        "the rejected batch must actually reach the collector"
    );
}
