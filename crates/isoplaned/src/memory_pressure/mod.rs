//! Pressure monitoring belongs to the server. It samples the operating
//! system and adjusts fresh admission without ever seeing a candidate list.
mod sampling;
pub use sampling::{
    MemoryBytes, MemoryPressureError, MemoryPressureSource, MemorySample, ReclamationConfig,
    SystemMemoryPressure,
};

use crate::capacity::LocalExecutionCapacity;
use isoplane_execution::execution_engine::{ExecutionEngine, ReclaimProgress};
use parking_lot::Mutex;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub struct MemoryPressureMonitor {
    engine: Weak<ExecutionEngine>,
    capacity: Arc<LocalExecutionCapacity>,
    pressure: Arc<dyn MemoryPressureSource>,
    policy: ReclamationConfig,
    reclaiming: Mutex<bool>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl MemoryPressureMonitor {
    pub(crate) fn new(
        engine: &Arc<ExecutionEngine>,
        capacity: &Arc<LocalExecutionCapacity>,
        policy: ReclamationConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            engine: Arc::downgrade(engine),
            capacity: capacity.clone(),
            pressure: Arc::new(SystemMemoryPressure),
            policy,
            reclaiming: Default::default(),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        })
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
        interval: Duration,
        stop: CancellationToken,
    ) {
        let weak = Arc::downgrade(self);
        let shutdown = self.stop.clone();
        self.tasks.spawn_on(async move {
            let mut ticks=tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select!{
                    biased;
                    ()=stop.cancelled()=>return,
                    ()=shutdown.cancelled()=>return,
                    _=ticks.tick()=>{},
                }
                let Some(monitor)=weak.upgrade() else {return;};
                let stopping=stop.clone();
                let pass=tokio::task::spawn_blocking(move|| monitor.reclaim_memory(&stopping)).await;
                match pass{
                    Ok(Ok(()))=>{},
                    Ok(Err(error))=>tracing::warn!(%error,"host memory sample failed, retaining the current admission gate"),
                    Err(error)=>tracing::error!(%error,"memory pressure task failed"),
                }
            }
        },runtime);
    }

    pub(crate) async fn join(&self) {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// A pass ends at recovery, failure, shutdown or exhaustion. A skipped
    /// victim releases no capacity. Every release requires a fresh sample.
    #[tracing::instrument(name = "node_memory_reclamation", skip_all)]
    fn reclaim_memory(&self, stop: &CancellationToken) -> Result<(), MemoryPressureError> {
        let Some(mut reclaiming) = self.reclaiming.try_lock() else {
            return Ok(());
        };
        while !stop.is_cancelled() && !self.stop.is_cancelled() {
            let Some(engine) = self.engine.upgrade() else {
                break;
            };
            let sample = self.pressure.sample()?;
            if stop.is_cancelled() || self.stop.is_cancelled() {
                break;
            }
            *reclaiming = self.policy.pressure_requested(sample, *reclaiming);
            if !*reclaiming {
                self.capacity.pause_starts(false);
                break;
            }
            match engine.reclaim_step() {
                ReclaimProgress::Stopped => break,
                ReclaimProgress::Released => continue,
                ReclaimProgress::Exhausted => {
                    self.capacity.pause_starts(true);
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/common/runtime_inventory.rs"]
mod runtime_inventory;

#[cfg(test)]
mod tests {
    use super::runtime_inventory;
    use super::*;

    use isoplane_test_support::WAT_DISPATCH_ID;

    #[tokio::test]
    async fn memory_pressure_pauses_activation_while_a_started_http_request_can_resume() {
        use isoplane_contracts::config::LifecycleTier;
        use isoplane_contracts::guest::result::ResultRecord;

        let mut directory_builder = tempfile::Builder::new();
        {
            use std::os::unix::fs::PermissionsExt;
            directory_builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = directory_builder
            .tempdir()
            .expect("create owned node snapshot directory");
        let mut config = crate::CommandInputs::from_toml(r#"owner = "acme""#)
            .expect("a configuration naming only its owner");
        let app = "app".to_owned();
        let version = "v1".to_owned();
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
        config.apps.push(crate::configuration::ApplicationPolicy {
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
        let package = isoplane_local::catalog::AdmittedPackage {
            runtime: isoplane_contracts::identity::RuntimeVersion::RawWasm,
            module: isoplane_sandbox::wasm_sandbox::api::ModuleInput::new(&wasm),
            files: Default::default(),
        };
        let settings = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            &node.cfg.owner,
            isoplane_contracts::identity::Revision::new(&app, &version),
            Default::default(),
            vec![],
        )
        .unwrap();
        let (installed, _) = node
            .prepare_fixture(&manifest, package, settings, None)
            .await
            .unwrap();
        cells
            .install_application(&node.cfg.owner, installed)
            .await
            .expect("register the real guest for memory reclamation");
        node.routes
            .insert(
                node.execution
                    .target(
                        &isoplane_contracts::identity::Revision::new(&app, &version),
                        isoplane_contracts::identity::CodeTier::Fast,
                    )
                    .expect("registered fixture"),
                std::slice::from_ref(&hostname),
            )
            .expect("publish the fixture route");
        let cell = cells.cells().first().expect("one real cell").clone();
        let pressure = Arc::new(ControlledPressure(std::sync::atomic::AtomicU64::new(100)));
        let coordinator = MemoryPressureMonitor {
            engine: Arc::downgrade(&cell),
            capacity: cells.capacity.clone(),
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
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
            .reclaim_memory(&CancellationToken::new())
            .expect("sample healthy memory");
        assert_eq!(
            cell.instance_state(instance),
            Some(LifecycleTier::Parked),
            "healthy memory must retain the waiting guest's resident Store"
        );
        pressure.0.store(0, std::sync::atomic::Ordering::SeqCst);
        coordinator
            .reclaim_memory(&CancellationToken::new())
            .expect("sample exhausted memory");
        assert!(cells.capacity.paused());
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
            .reclaim_memory(&CancellationToken::new())
            .expect("sample recovered memory");
        assert!(!cells.capacity.paused());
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

#[cfg(test)]
mod policy_tests;
