use isoplane_ingress::IngressMetrics;
use prometheus::{proto, TextEncoder};

use crate::admin::{Latency, NodeSnapshot};

fn metric(labels: &[(&str, &str)]) -> proto::Metric {
    let mut metric = proto::Metric::default();
    metric.set_label(
        labels
            .iter()
            .map(|(name, value)| {
                let mut label = proto::LabelPair::default();
                label.set_name((*name).to_owned());
                label.set_value((*value).to_owned());
                label
            })
            .collect(),
    );
    metric
}

fn family(
    name: &str,
    help: &str,
    kind: proto::MetricType,
    metrics: Vec<proto::Metric>,
) -> proto::MetricFamily {
    let mut family = proto::MetricFamily::default();
    family.set_name(name.to_owned());
    family.set_help(help.to_owned());
    family.set_field_type(kind);
    family.set_metric(metrics);
    family
}

fn counter(labels: &[(&str, &str)], value: f64) -> proto::Metric {
    let mut metric = metric(labels);
    let mut counter = proto::Counter::default();
    counter.set_value(value);
    metric.set_counter(counter);
    metric
}

fn gauge(labels: &[(&str, &str)], value: f64) -> proto::Metric {
    let mut metric = metric(labels);
    let mut gauge = proto::Gauge::default();
    gauge.set_value(value);
    metric.set_gauge(gauge);
    metric
}

fn latency_family(node: &str, name: &str, help: &str, latency: Latency) -> proto::MetricFamily {
    summary_family(
        node,
        name,
        help,
        latency.count,
        latency.sum_us,
        vec![
            quantile(0.5, latency.p50_us as f64),
            quantile(0.99, latency.p99_us as f64),
        ],
    )
}

fn quantile(quantile: f64, value: f64) -> proto::Quantile {
    let mut sample = proto::Quantile::default();
    sample.set_quantile(quantile);
    sample.set_value(value);
    sample
}

fn summary(count: u64, sum: f64, quantiles: Vec<proto::Quantile>) -> proto::Summary {
    let mut summary = proto::Summary::default();
    summary.set_sample_count(count);
    summary.set_sample_sum(sum);
    summary.set_quantile(quantiles);
    summary
}

fn summary_family(
    node: &str,
    name: &str,
    help: &str,
    count: u64,
    sum: f64,
    quantiles: Vec<proto::Quantile>,
) -> proto::MetricFamily {
    let mut metric = metric(&[("node", node)]);
    metric.set_summary(summary(count, sum, quantiles));
    family(name, help, proto::MetricType::SUMMARY, vec![metric])
}

/// Encodes one node snapshot using Prometheus text exposition version 0.0.4.
pub fn render(node: &str, proxy: &IngressMetrics, snap: NodeSnapshot) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let node_labels = [("node", node)];
    let mut families = vec![
        family(
            "isoplane_activation_paused",
            "New residency paused after safe memory eviction was exhausted",
            proto::MetricType::GAUGE,
            vec![gauge(&node_labels, f64::from(snap.activation_paused))],
        ),
        family(
            "isoplane_memory_refusals_total",
            "Requests refused by memory admission",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.memory_refusals as f64)],
        ),
        family(
            "isoplane_dispatches_total",
            "Dispatches handled, by code tier",
            proto::MetricType::COUNTER,
            vec![
                counter(
                    &[("node", node), ("tier", "fast")],
                    proxy.dispatches_tier_fast.load(Relaxed) as f64,
                ),
                counter(
                    &[("node", node), ("tier", "optimized")],
                    proxy.dispatches_tier_optimized.load(Relaxed) as f64,
                ),
            ],
        ),
        family(
            "isoplane_ingress_responses_total",
            "HTTP response heads handed to the transport, by status class",
            proto::MetricType::COUNTER,
            ["1xx", "2xx", "3xx", "4xx", "5xx"]
                .into_iter()
                .zip(&proxy.committed[1..])
                .map(|(status, value)| {
                    counter(
                        &[("node", node), ("class", status)],
                        value.load(Relaxed) as f64,
                    )
                })
                .collect(),
        ),
        family(
            "isoplane_http_delivery_total",
            "Request delivery including failures after committing a status",
            proto::MetricType::COUNTER,
            [
                ("complete", snap.execution.http_delivered),
                ("cancelled", snap.execution.http_cancelled),
                ("body_error", snap.execution.http_body_errors),
            ]
            .into_iter()
            .map(|(outcome, n)| counter(&[("node", node), ("outcome", outcome)], n as f64))
            .collect(),
        ),
        family(
            "isoplane_execution_admission_total",
            "Execution admissions by decision",
            proto::MetricType::COUNTER,
            [
                ("accepted", snap.execution.accepted),
                ("refused", snap.execution.refused),
            ]
            .into_iter()
            .map(|(decision, n)| counter(&[("node", node), ("decision", decision)], n as f64))
            .collect(),
        ),
        family(
            "isoplane_execution_outcomes_total",
            "Settled work by execution outcome, independent of HTTP delivery",
            proto::MetricType::COUNTER,
            [
                ("success", snap.execution.succeeded),
                ("failure", snap.execution.failed),
                ("cancelled", snap.execution.cancelled),
                ("budget_exit", snap.execution.budget_exits),
                ("kill", snap.execution.killed),
            ]
            .into_iter()
            .map(|(outcome, n)| counter(&[("node", node), ("outcome", outcome)], n as f64))
            .collect(),
        ),
        family(
            "isoplane_execution_incomplete_total",
            "Settled work with a missing measurement",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.execution.incomplete as f64)],
        ),
        family(
            "isoplane_execution_events_dropped_total",
            "Execution events dropped by observer intake",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.execution.dropped as f64)],
        ),
        family(
            "isoplane_cell_dispatches_total",
            "Dispatches observed inside the cell",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.dispatches_total as f64)],
        ),
        family(
            "isoplane_occupancy_ms_total",
            "Measured occupied-worker milliseconds over execution and reactor intervals",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.occupancy_ms_total)],
        ),
        latency_family(
            node,
            "isoplane_activation_us",
            "Cold activation from a local template",
            snap.activation,
        ),
        family(
            "isoplane_instances",
            "Instances by lifecycle state",
            proto::MetricType::GAUGE,
            [
                ("hot", snap.instances_hot),
                ("parked", snap.instances_parked),
            ]
            .into_iter()
            .map(|(tier, value)| gauge(&[("node", node), ("tier", tier)], value as f64))
            .collect(),
        ),
        family(
            "isoplane_traps_total",
            "Guest faults. Traps are never retried on the same memory.",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.traps_total as f64)],
        ),
        family(
            "isoplane_trap_rate",
            "Traps per dispatch",
            proto::MetricType::GAUGE,
            vec![gauge(
                &node_labels,
                snap.traps_total as f64 / snap.dispatches_total.max(1) as f64,
            )],
        ),
        family(
            "isoplane_hang_breaker_rejections_total",
            "Requests refused by the hang breaker",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.breaker_rejections as f64)],
        ),
        family(
            "isoplane_instance_transitions_refused_total",
            "Lifecycle transitions an instance slot refused. Any count is a host defect.",
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, snap.refused_transitions as f64)],
        ),
    ];
    for (name, help, value) in [
        (
            "isoplane_proxy_requests_total",
            "HTTP requests handled after the shutdown check",
            proxy.requests_total.load(Relaxed),
        ),
        (
            "isoplane_ingress_accepted_total",
            "HTTP invocations accepted by execution",
            proxy.accepted.load(Relaxed),
        ),
        (
            "isoplane_proxy_requests_unrouted_total",
            "Requests with no matching route",
            proxy.requests_404.load(Relaxed),
        ),
        (
            "isoplane_proxy_requests_shed_total",
            "Requests refused at the edge before cells saturated",
            proxy.requests_shed.load(Relaxed),
        ),
        (
            "isoplane_proxy_requests_failed_total",
            "Dispatches that returned an error",
            proxy.requests_failed.load(Relaxed),
        ),
    ] {
        families.push(family(
            name,
            help,
            proto::MetricType::COUNTER,
            vec![counter(&node_labels, value as f64)],
        ));
    }
    families.push(family(
        "isoplane_proxy_route_generation",
        "Generation of the installed application routing snapshot",
        proto::MetricType::GAUGE,
        vec![gauge(
            &node_labels,
            proxy.route_generation.load(Relaxed) as f64,
        )],
    ));
    for (name, help, histogram) in [
        (
            "isoplane_proxy_request_latency_us",
            "End-to-end latency observed at the proxy",
            &proxy.request_latency,
        ),
        (
            "isoplane_proxy_admission_wait_us",
            "Time spent queued at admission before a slot freed",
            &proxy.admission_wait,
        ),
    ] {
        let mut metric = metric(&node_labels);
        metric.set_summary(summary(
            histogram.count(),
            histogram.sum_us() as f64,
            vec![
                quantile(0.5, histogram.p50_us()),
                quantile(0.99, histogram.p99_us()),
            ],
        ));
        families.push(family(name, help, proto::MetricType::SUMMARY, vec![metric]));
    }
    TextEncoder::new().encode_to_string(&families).expect(
        "all families above have nonempty names and samples, and String writing cannot fail",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    fn snap() -> NodeSnapshot {
        NodeSnapshot {
            execution: Default::default(),
            dispatches_total: 12,
            activation_paused: true,
            memory_refusals: 9,
            occupancy_ms_total: 4.25,
            activation: Latency {
                p50_us: 700,
                p99_us: 4000,
                count: 4,
                sum_us: 5900.0,
            },
            instances_hot: 1,
            instances_parked: 3,
            traps_total: 1,
            breaker_rejections: 0,
            refused_transitions: 0,
        }
    }

    #[test]
    fn summaries_and_totals_come_from_the_observations() {
        let snapshot = snap();
        let proxy = IngressMetrics::new();
        proxy.request_latency.record_us(1);
        proxy.request_latency.record_us(3);
        let text = render("n1", &proxy, snapshot);
        for sample in [
            "isoplane_activation_paused{node=\"n1\"} 1",
            "isoplane_memory_refusals_total{node=\"n1\"} 9",
            "isoplane_activation_us_sum{node=\"n1\"} 5900",
            "isoplane_activation_us_count{node=\"n1\"} 4",
            "isoplane_proxy_request_latency_us_sum{node=\"n1\"} 4",
            "isoplane_proxy_request_latency_us_count{node=\"n1\"} 2",
        ] {
            assert!(
                text.lines().any(|line| line == sample),
                "missing {sample}: {text}"
            );
        }
    }

    #[test]
    fn every_series_the_node_publishes_is_present() {
        let p = IngressMetrics::new();
        p.requests_total.store(9, Relaxed);
        p.dispatches_tier_fast.store(4, Relaxed);
        let out = render("n1", &p, snap());
        for series in [
            "isoplane_dispatches_total",
            "isoplane_occupancy_ms_total",
            "isoplane_activation_us",
            "isoplane_instances",
            "isoplane_trap_rate",
        ] {
            assert!(out.contains(series), "missing {series} from /metrics");
        }
        assert!(
            out.contains("tier=\"fast\"} 4"),
            "dispatches are counted per tier"
        );
    }

    #[test]
    fn latency_quantiles_are_published_as_the_snapshot_gives_them() {
        let out = render("n1", &IngressMetrics::new(), snap());
        for sample in [
            "isoplane_activation_us{node=\"n1\",quantile=\"0.5\"} 700",
            "isoplane_activation_us{node=\"n1\",quantile=\"0.99\"} 4000",
        ] {
            assert!(
                out.lines().any(|line| line == sample),
                "missing {sample}: {out}"
            );
        }
    }

    #[test]
    fn an_empty_node_renders_without_dividing_by_zero() {
        let out = render("n1", &IngressMetrics::new(), NodeSnapshot::default());
        assert!(
            out.contains("isoplane_trap_rate{node=\"n1\"} 0"),
            "no dispatches is a zero rate, not a NaN"
        );
        assert!(!out.contains("NaN"), "nothing renders as NaN");
    }
}
