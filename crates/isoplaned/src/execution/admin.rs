use std::sync::Arc;

use super::NodeCells;

/// Read-only measurements from the execution cells.
pub struct CellMetrics {
    cells: Arc<NodeCells>,
}

impl CellMetrics {
    /// Reads measurements from the supplied execution pool.
    pub fn new(cells: Arc<NodeCells>) -> Self {
        CellMetrics { cells }
    }

    /// Counters summed across cells, quantiles at their maximum, tenants
    /// merged. `None` for a node with no cells.
    fn merged(&self) -> Option<isoplane_execution::execution_engine::ExecutionSnapshot> {
        let mut acc: Option<isoplane_execution::execution_engine::ExecutionSnapshot> = None;
        for c in self.cells.cells() {
            let s = c.metrics();
            acc = Some(match acc {
                None => s,
                Some(mut a) => {
                    a.dispatches += s.dispatches;
                    a.traps += s.traps;
                    a.breaker_rejections += s.breaker_rejections;
                    a.refused_transitions += s.refused_transitions;
                    a.parked += s.parked;
                    a.hot += s.hot;
                    for (tenant, occupancy_ns) in s.tenant_occupancy_ns {
                        *a.tenant_occupancy_ns.entry(tenant).or_default() += occupancy_ns;
                    }
                    // Quantiles do not add; a node is as slow as its slowest
                    // cell.
                    a.activation_p50_us = a.activation_p50_us.max(s.activation_p50_us);
                    a.activation_p99_us = a.activation_p99_us.max(s.activation_p99_us);
                    a
                }
            });
        }
        acc
    }
}

impl crate::admin::NodeAdmin for CellMetrics {
    fn snapshot(&self) -> crate::admin::NodeSnapshot {
        let Some(m) = self.merged() else {
            return crate::admin::NodeSnapshot::default();
        };
        let cells = self.cells.cells();
        let activation_count = cells
            .iter()
            .map(|cell| cell.metrics_raw().activation_us.count())
            .sum();
        let activation_sum_us = cells
            .iter()
            .map(|cell| cell.metrics_raw().activation_us.sum())
            .sum::<u128>();
        crate::admin::NodeSnapshot {
            execution: self.cells.observer.snapshot(),
            dispatches_total: m.dispatches,
            occupancy_ms_total: m
                .tenant_occupancy_ns
                .values()
                .copied()
                .fold(0, u64::saturating_add) as f64
                / 1e6,
            activation: crate::admin::Latency {
                p50_us: m.activation_p50_us,
                p99_us: m.activation_p99_us,
                count: activation_count,
                sum_us: activation_sum_us as f64,
            },
            activation_paused: self.cells.capacity.paused(),
            memory_refusals: cells
                .iter()
                .map(|cell| {
                    cell.metrics_raw()
                        .memory_refusals
                        .load(std::sync::atomic::Ordering::Relaxed)
                })
                .sum(),
            instances_hot: m.hot,
            instances_parked: m.parked,
            traps_total: m.traps,
            breaker_rejections: m.breaker_rejections,
            refused_transitions: m.refused_transitions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::NodeAdmin;
    use isoplane_harness::fakes::{FakeActivator, FakeBehaviour, Step};
    use std::time::Duration;
    use {
        isoplane_contracts::identity::Revision,
        isoplane_sandbox::wasm_sandbox::image::InstanceSource,
    };

    fn node() -> (tempfile::TempDir, Arc<NodeCells>) {
        let mut builder = tempfile::Builder::new();
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir().expect("private node directory");
        let mut config = crate::configuration::CommandInputs::from_toml(include_str!(
            "../../tests/fixtures/node.toml"
        ))
        .expect("small test engine");
        config.data_dir = directory.path().to_owned();
        config.host.execution = isoplane_harness::fakes::execution_config("metrics");
        config.host.execution.breaker.kill_threshold = 1;
        let cells = NodeCells::build_with_destinations(
            &config,
            isoplane_local::catalog::DeploymentRecords::open(directory.path()).unwrap(),
            Arc::new(isoplane_sandbox::wasm_sandbox::network::PublicDestinations::default()),
            crate::configuration::ServerConfiguration::validate(config.clone())
                .unwrap()
                .profile(),
        )
        .expect("node accounting");
        (directory, cells)
    }

    fn register(
        cell: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
        behaviour: FakeBehaviour,
    ) -> Revision {
        register_version(cell, "v1", behaviour)
    }

    fn register_version(
        cell: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
        version: &str,
        behaviour: FakeBehaviour,
    ) -> Revision {
        let activator = Arc::new(FakeActivator::named(
            Revision::new("app", version),
            behaviour,
        ));
        let module = activator.module().clone();
        cell.register_module(
            "owner",
            activator,
            toml::from_str("name='app'\nguest_memory_bytes=134217728")
                .expect("manifest within the test server memory limit"),
        )
        .expect("registered module");
        module
    }

    fn dispatch(
        cell: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
        module: &Revision,
    ) -> isoplane_execution::execution_engine::testing::InvocationReply {
        let request = isoplane_contracts::guest::HttpRequest {
            method: "GET".into(),
            url: "http://app.example/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        };
        cell.dispatch_blocking(
            module,
            isoplane_execution::execution_engine::testing::RequestRoute::Handler {
                route: "/".into(),
            },
            cell.http_record(module, request),
            Duration::from_secs(10),
        )
        .expect("dispatch result")
    }

    fn scrape(cells: Arc<NodeCells>) -> String {
        let admin = CellMetrics::new(cells);
        crate::metrics::render(
            "node",
            &isoplane_ingress::IngressMetrics::new(),
            admin.snapshot(),
        )
    }

    #[test]
    fn the_public_scrape_includes_reactor_work_after_dispatch_completion_and_retirement() {
        let (_directory, cells) = node();
        let cell = &cells.cells()[0];
        let mut behaviour = FakeBehaviour::done();
        behaviour.slice_occupancy = Some(Duration::from_millis(2));
        let module = register(cell, behaviour);
        assert_eq!(dispatch(cell, &module).status, 200);
        let meters = cell.meters(&module).expect("application meter");
        meters.record_interval(Some(3_000_000));
        let text = scrape(cells.clone());
        assert!(
            text.lines()
                .any(|line| line == "isoplane_occupancy_ms_total{node=\"node\"} 5"),
            "the scrape must include both the guest slice and reactor interval: {text}"
        );
        register(cell, FakeBehaviour::done());
        meters.record_interval(Some(250_000));
        let text = scrape(cells.clone());
        assert!(
            text.lines()
                .any(|line| line == "isoplane_occupancy_ms_total{node=\"node\"} 5.25"),
            "retirement and replacement must retain lifetime usage and late reactor polls: {text}"
        );
        cell.shutdown_blocking();
    }

    #[test]
    fn the_public_scrape_counts_a_refused_instance_transition() {
        let (_directory, cells) = node();
        let cell = cells.cells()[0].clone();
        let (entered, started) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let module = register(
            &cell,
            FakeBehaviour::program([Step::Hold {
                entered,
                release: Arc::new(parking_lot::Mutex::new(held)),
            }]),
        );
        let refused = "isoplane_instance_transitions_refused_total{node=\"node\"}";
        let text = scrape(cells.clone());
        assert!(
            text.lines().any(|line| line == format!("{refused} 0")),
            "the series exists before any refusal: {text}"
        );
        let running = {
            let cell = cell.clone();
            std::thread::spawn(move || dispatch(&cell, &module))
        };
        started
            .recv_timeout(Duration::from_secs(10))
            .expect("the slice must start");
        cell.slot(cell.resident_ids()[0])
            .expect("the running instance")
            .discard();
        drop(release);
        assert_eq!(
            running.join().expect("dispatch thread").status,
            200,
            "the dispatch whose instance was lost is still answered"
        );
        // The cell answers a dispatch before it returns the instance to its
        // pool, which is where the park is refused. Stopping the cell joins
        // the thread doing that.
        cell.shutdown_blocking();
        let text = scrape(cells.clone());
        assert!(
            text.lines().any(|line| line == format!("{refused} 1")),
            "the refused park of the discarded instance is counted: {text}"
        );
    }

    #[test]
    fn the_public_scrape_counts_breaker_rejections_and_keeps_them_after_a_deploy() {
        let (_directory, cells) = node();
        let cell = &cells.cells()[0];
        let module = register(cell, FakeBehaviour::program([Step::HardKill]));
        assert_eq!(
            dispatch(cell, &module).completion,
            isoplane_sandbox::wasm_sandbox::Completion::BudgetKill
        );
        for _ in 0..2 {
            assert_eq!(
                dispatch(cell, &module).trap.as_deref(),
                Some("breaker_open")
            );
        }
        let before = scrape(cells.clone());
        // A deploy recovers: the breaker is keyed by version.
        let deployed = register_version(cell, "v2", FakeBehaviour::done());
        assert_eq!(dispatch(cell, &deployed).status, 200);
        let after = scrape(cells.clone());
        for text in [before, after] {
            assert!(
                text.lines()
                    .any(|line| line == "# TYPE isoplane_hang_breaker_rejections_total counter"),
                "{text}"
            );
            assert!(
                text.lines()
                    .any(|line| line == "isoplane_hang_breaker_rejections_total{node=\"node\"} 2"),
                "recovery preserves the cumulative refusal count: {text}"
            );
        }
        cell.shutdown_blocking();
    }
}
