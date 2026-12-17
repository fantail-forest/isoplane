use std::sync::{Arc, Weak};
use std::time::Duration;

use isoplane_host::memory_pressure::{MemoryPressureSource, SystemMemoryPressure};

/// Reclaims across cells using a single host memory sample and admission policy.
pub(crate) struct Coordinator {
    cells: Weak<crate::execution::NodeCells>,
    pressure: Arc<dyn MemoryPressureSource>,
    policy: isoplane_host::memory_pressure::ReclamationConfig,
    reclaiming: std::sync::atomic::AtomicBool,
}

impl Coordinator {
    pub(crate) fn new(
        cells: &Arc<crate::execution::NodeCells>,
        policy: isoplane_host::memory_pressure::ReclamationConfig,
    ) -> Arc<Self> {
        for cell in cells.cells() {
            cell.set_node_coordinated_reclamation();
        }
        Arc::new(Self {
            cells: Arc::downgrade(cells),
            pressure: Arc::new(SystemMemoryPressure),
            policy,
            reclaiming: Default::default(),
        })
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
        interval: Duration,
        stop: tokio_util::sync::CancellationToken,
    ) {
        let weak = Arc::downgrade(self);
        runtime.spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = ticks.tick() => {},
                }
                let Some(coordinator) = weak.upgrade() else {
                    return;
                };
                let result = tokio::select! {
                    _ = stop.cancelled() => return,
                    result = coordinator.reclaim_memory() => result,
                };
                if let Err(error) = result {
                    tracing::warn!(%error, "node memory reclamation failed");
                }
            }
        });
    }

    #[tracing::instrument(name = "node_memory_reclamation", skip_all)]
    async fn reclaim_memory(&self) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        let Some(cells) = self.cells.upgrade() else {
            return Ok(());
        };
        let mut candidates = None;
        let mut checked_prefetch = false;
        loop {
            let sample = self.pressure.sample()?;
            let reclaim = self
                .policy
                .pressure_requested(sample, self.reclaiming.load(Ordering::Relaxed));
            self.reclaiming.store(reclaim, Ordering::Relaxed);
            if !reclaim {
                for cell in cells.cells() {
                    cell.set_activation_paused(false);
                }
                return Ok(());
            }
            if !checked_prefetch {
                checked_prefetch = true;
                let cells = cells.clone();
                let freed = tokio::task::spawn_blocking(move || {
                    let mut freed = false;
                    for cell in cells.cells() {
                        freed |= cell.release_prefetched_mappings();
                    }
                    freed
                })
                .await?;
                if freed {
                    continue;
                }
            }
            let remaining = candidates.get_or_insert_with(|| {
                let mut all: Vec<_> = cells
                    .cells()
                    .iter()
                    .flat_map(|cell| {
                        cell.reclamation_candidates()
                            .into_iter()
                            .map(move |candidate| (cell.clone(), candidate))
                    })
                    .collect();
                all.sort_by_key(|(_, c)| (c.kind, c.last_used_ms, c.instance));
                all.into_iter()
            });
            let Some((cell, candidate)) = remaining.next() else {
                for cell in cells.cells() {
                    cell.set_activation_paused(true);
                }
                return Ok(());
            };
            tokio::task::spawn_blocking(move || cell.reclaim_candidate(candidate)).await?;
        }
    }
}

#[cfg(test)]
#[path = "../tests/common/runtime_inventory.rs"]
mod runtime_inventory;

#[cfg(test)]
mod tests {
    use super::runtime_inventory;
    use super::*;
    use isoplane_host::memory_pressure::{MemoryBytes, MemoryPressureError, MemorySample};
    use isoplane_test_support::WAT_DISPATCH_ID;

    #[tokio::test]
    async fn memory_pressure_pauses_activation_while_a_started_http_request_can_resume() {
        use isoplane_contracts::guest::result::ResultRecord;
        use isoplane_host::LifecycleTier;

        let mut directory_builder = tempfile::Builder::new();
        {
            use std::os::unix::fs::PermissionsExt;
            directory_builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = directory_builder
            .tempdir()
            .expect("create owned node snapshot directory");
        let mut config = crate::NodeConfig::from_toml(r#"owner = "acme""#)
            .expect("a configuration naming only its owner");
        let app = "app".to_owned();
        let version = "v1".to_owned();
        let tenant = config.owner.clone();
        let hostname = "app.example".to_owned();
        let manifest: isoplane_contracts::config::AppManifest =
            serde_json::from_value(serde_json::json!({
                "name": app,
                "guest_memory_bytes": 2 * isoplane_contracts::guest::WASM_PAGE_SIZE,
            }))
            .expect("fixture manifest must describe its memory ceiling");
        config.preparation = Some(toml::from_str("").unwrap());
        config.preparation.as_mut().unwrap().runtimes =
            Some(runtime_inventory::install(directory.path()));
        config.apps.push(crate::config::AppConfig {
            manifest: manifest.clone(),
            hosts: vec![hostname.clone()],
        });
        config.data_dir = directory.path().to_path_buf();
        config.engine.max_instances = 2;
        config.engine.memory_limit_mib = 16;
        config.engine.guard_mib = 16;
        let node = crate::Node::build(config).expect("assemble a real node");
        // This test drives reclamation itself, under a pressure it controls.
        node.background.cancel();
        let cells = node.execution.clone();
        let response =
            postcard::to_allocvec(&isoplane_contracts::guest::invocation::ResponseHead {
                status: 200,
                headers: vec![],
                body: b"resumed".to_vec(),
                streaming: false,
            })
            .expect("encode the fixture HTTP response");
        let escaped = isoplane_test_support::wat_bytes(&response);
        let pending = isoplane_contracts::guest::status::PollStatus::Pending.encode();
        let wasm = wat::parse_str(format!(r#"(module
            (import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))
            (import "isoplane" "resp_new" (func $response (param i32 i32 i64) (result i32)))
            {WAT_DISPATCH_ID}
        (memory (export "memory") 2 2)
            (global $phase (export "phase") (mut i32) (i32.const 0))
            (data (i32.const 1024) "{escaped}")
            (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 16384))
            (func (export "isoplane_handle") (param i32 i32) (result i64)
                (global.set $phase (i32.const 1))
                (i32.store (i32.const 8192) (i32.const 123456))
                (drop (call $timer (i64.const 600000)))
                (i64.const {pending}))
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64)
                (if (i32.ne (global.get $phase) (i32.const 1)) (then unreachable))
                (if (i32.ne (i32.load (i32.const 8192)) (i32.const 123456)) (then unreachable))
                (i64.shl (i64.extend_i32_u (call $response (i32.const 1024) (i32.const {}) (call $dispatch_id (local.get 1)))) (i64.const 32))))"#, response.len()))
            .expect("assemble the returned-stack continuation fixture");
        cells
            .install_prepared(&node.cfg, &version, &manifest, &wasm)
            .await
            .expect("register the real guest for memory reclamation");
        node.routes
            .insert(
                isoplane_contracts::identity::InvocationTarget {
                    app: app.clone(),
                    tenant: tenant.clone(),
                    version: version.clone(),
                    tier: isoplane_contracts::identity::CodeTier::Fast,
                },
                std::slice::from_ref(&hostname),
            )
            .expect("publish the fixture route");
        let cell = cells.cells().first().expect("one real cell").clone();
        let pressure = Arc::new(ControlledPressure(std::sync::atomic::AtomicU64::new(100)));
        let coordinator = Coordinator {
            cells: Arc::downgrade(&cells),
            pressure: pressure.clone(),
            policy: node.cfg.host.reclamation,
            reclaiming: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind owned HTTP listener");
        let address = listener.local_addr().expect("read owned HTTP endpoint");
        let serving = tokio::spawn(node.clone().serve(listener));
        let request = tokio::spawn(async move {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("build local HTTP client")
                .get(format!("http://{address}/"))
                .header("host", hostname)
                .send()
                .await
                .expect("real HTTP dispatch must finish")
        });
        let (instance, future) = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let futures = cell.futures().live_guest_future_ids();
                if let ([instance], [future]) = (cell.resident_ids().as_slice(), futures.as_slice())
                {
                    if cell.instance_state(*instance) == Some(LifecycleTier::Parked) {
                        break (*instance, *future);
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the HTTP guest must return and wait on one host future");
        coordinator
            .reclaim_memory()
            .await
            .expect("sample healthy memory");
        assert_eq!(
            cell.instance_state(instance),
            Some(LifecycleTier::Parked),
            "healthy memory must retain the waiting guest's resident Store"
        );
        pressure.0.store(0, std::sync::atomic::Ordering::SeqCst);
        coordinator
            .reclaim_memory()
            .await
            .expect("sample exhausted memory");
        assert!(cell.activation_paused());
        assert_eq!(cell.instance_state(instance), Some(LifecycleTier::Parked));
        cell.complete_future(future, ResultRecord::Ok(vec![]));
        let response = tokio::time::timeout(Duration::from_secs(60), request)
            .await
            .expect("host completion must wake the HTTP request")
            .expect("join HTTP client");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "the restored continuation must finish the original HTTP response"
        );
        assert_eq!(
            response.bytes().await.expect("read HTTP body").as_ref(),
            b"resumed",
            "pressure restoration must preserve the guest's modified memory and global state"
        );
        pressure.0.store(100, std::sync::atomic::Ordering::SeqCst);
        coordinator
            .reclaim_memory()
            .await
            .expect("sample recovered memory");
        assert!(!cell.activation_paused());
        node.shutdown();
        serving
            .await
            .expect("join real listener")
            .expect("listener shutdown must succeed");
        drop(cell);
        drop(cells);
        tokio::task::spawn_blocking(move || drop(node))
            .await
            .expect("drop the cell runtime outside its async executor");
    }

    struct ControlledPressure(std::sync::atomic::AtomicU64);
    impl MemoryPressureSource for ControlledPressure {
        fn sample(&self) -> Result<MemorySample, MemoryPressureError> {
            Ok(MemorySample {
                available: MemoryBytes(self.0.load(std::sync::atomic::Ordering::SeqCst)),
                total: MemoryBytes(100),
            })
        }
    }
}
