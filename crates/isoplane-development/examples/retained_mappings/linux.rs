#![forbid(unsafe_code)]
use anyhow::{ensure, Context, Result};
use isoplane_contracts::identity::DispatchId;

use isoplane_contracts::guest::invocation::{DispatchKind, GuestDispatch, HttpRequest};
use isoplane_contracts::identity::{InstanceId, Revision};
use isoplane_sandbox::wasm_sandbox::PreparedIdentity;
use isoplane_sandbox::wasm_sandbox::{
    testing::{PlatformServices, ReservedMapping, StoreBackend, TemplateImage},
    Completion, RemainingBudget, SandboxProfile, WasmSandbox,
};
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::time::Instant;
use {
    isoplane_execution::execution_engine::testing::InstanceExecution,
    isoplane_sandbox::wasm_sandbox::testing::ApplicationPolicy,
};

fn initialization_budget() -> RemainingBudget {
    RemainingBudget {
        occupancy_ms: isoplane_contracts::capacity::InitializationLimits::default().occupancy_ms,
        slice_wall_ms_cap: isoplane_contracts::capacity::InitializationLimits::default().wall_ms,
        spent_ns: 0,
    }
}

fn request_budget() -> RemainingBudget {
    RemainingBudget {
        occupancy_ms: isoplane_contracts::config::Limits::default().occupancy_ms_per_dispatch,
        slice_wall_ms_cap: isoplane_execution::execution_engine::ExecutionConfig::default()
            .slice_wall_ms_cap,
        spent_ns: 0,
    }
}

fn bindings(id: usize) -> Box<dyn PlatformServices> {
    Box::new(
        InstanceExecution::new(
            InstanceId::fixture(id as u64),
            ApplicationPolicy {
                module: Revision::new(format!("unique-{id}"), "v1"),
                tenant: "mapping-experiment".into(),
                limits: isoplane_contracts::config::Limits::default(),
                allowlist: None,
            },
            Arc::new(isoplane_execution::execution_engine::testing::ApplicationUsage::new()),
            None,
        )
        .bindings(),
    )
}

fn identity(id: usize) -> PreparedIdentity {
    PreparedIdentity {
        input_hash: [1; 32],
        runtime_profile: [2; 32],
        initialization_hash: *blake3::hash(&id.to_le_bytes()).as_bytes(),
    }
}

fn memory() -> Result<serde_json::Value> {
    Ok(
        serde_json::json!({"file_descriptors":std::fs::read_dir("/proc/self/fd")?.try_fold(0usize, |count, entry| entry.map(|_| count + 1))?, "smaps_rollup":std::fs::read_to_string("/proc/self/smaps_rollup")?,
        "status":std::fs::read_to_string("/proc/self/status")?, "vmas":std::fs::read_to_string("/proc/self/maps")?.lines().count()}),
    )
}

struct Guest {
    id: usize,
    template: TemplateImage,
    mapped: Option<Box<ReservedMapping>>,
}

fn templates(engine: &WasmSandbox, count: usize, storage: &Path) -> Result<Vec<Guest>> {
    let wasm = wat::parse_str(
        r#"(module
      (memory (export "memory") 2048 2048)
      (table (export "table") 32768 32768 funcref)
      (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 134213632))
      (func (export "isoplane_initialize_runtime") (result i64)
        (memory.fill (i32.const 0) (i32.const 1) (i32.const 75497472)) (i64.const 0))
      (func (export "isoplane_initialize") (result i64) (i64.const 0))
      (func (export "isoplane_handle") (param i32 i32) (result i64)
        (local $p i32)
        (loop $touch
          (i32.store (local.get $p) (i32.add (i32.load (local.get $p)) (i32.const 1)))
          (local.set $p (i32.add (local.get $p) (i32.const 4096)))
          (br_if $touch (i32.lt_u (local.get $p) (i32.const 16777216)))) (i64.const 0))
      (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#,
    )?;
    let source = engine.load_layer_source(&wasm)?;
    let mut initial = engine.open_fixture(&source, bindings(count))?;
    ensure!(
        initial
            .run_initialize_runtime(initialization_budget())
            .completion
            == Completion::Done,
        "baseline initialization failed"
    );
    let product =
        engine.prepare_runtime_baseline(&source, &mut initial, identity(0), Default::default())?;
    drop(initial);
    let base = engine.restore_capture(&product, None, storage)?;
    let mut guests = Vec::with_capacity(count);
    for id in 1..=count {
        let mut instance = engine.open_fixture(base.fixture(), bindings(id))?;
        ensure!(
            instance.run_initialize(initialization_budget()).completion == Completion::Done,
            "app initialization failed"
        );
        for offset in (0..72 * 1024 * 1024).step_by(512 * 1024) {
            instance.memory()[offset..offset + 4096].fill((id % 251) as u8);
            instance.memory()[offset..offset + 8].copy_from_slice(&(id as u64).to_le_bytes());
        }
        let product = engine.prepare_initialized_template_over(
            base.fixture(),
            &mut instance,
            identity(id),
            Default::default(),
        )?;
        drop(instance);
        let template = engine.restore_capture(&product, Some(&base), storage)?;
        guests.push(Guest {
            id,
            template: template.into_fixture(),
            mapped: None,
        });
    }
    Ok(guests)
}

fn run(
    engine: &WasmSandbox,
    guests: &mut [Guest],
    retain: bool,
    workers: usize,
) -> Result<Vec<serde_json::Value>> {
    let barrier = Barrier::new(workers.min(guests.len().div_ceil(guests.len().div_ceil(workers))));
    std::thread::scope(|scope| {
        let tasks: Vec<_> = guests.chunks_mut(guests.len().div_ceil(workers)).map(|chunk| {
            let barrier = &barrier;
            scope.spawn(move || -> Result<Vec<serde_json::Value>> {
                let record = GuestDispatch { dispatch_id: DispatchId::from_number(1), kind: DispatchKind::Http(HttpRequest {
                    method: "GET".into(), url: "https://mapping.test/".into(), path: "/".into(), query: vec![], headers: vec![],
                }), cancel_future: isoplane_contracts::identity::OperationId::NONE, occupancy_budget_ms: request_budget().occupancy_ms, pending_futures_limit: 64, now_ms: 0 };
                barrier.wait();
                let mut rows = Vec::new();
                for guest in chunk {
                    let start = Instant::now();
                    let mut instance: Box<dyn StoreBackend + Send> = match guest.mapped.take() {
                        Some(mapped) => mapped.activate(bindings(guest.id))?,
                        None => Box::new(engine.open_fixture(&guest.template, bindings(guest.id))?),
                    };
                    let activation_ms = start.elapsed().as_secs_f64()*1000.;
                    ensure!(u64::from_le_bytes(instance.memory()[..8].try_into()?) == guest.id as u64, "unique overlay identity lost");
                    ensure!(instance.dispatch(&record, request_budget()).completion == Completion::Done, "first dispatch failed");
                    let first_ms = start.elapsed().as_secs_f64()*1000.;
                    let second = Instant::now();
                    ensure!(instance.dispatch(&record, request_budget()).completion == Completion::Done, "second dispatch failed");
                    let second_ms = second.elapsed().as_secs_f64()*1000.;
                    if retain {
                        // This experiment deliberately resets to the template, with no continuation to preserve.
                        instance.capture_mutable_state()?;
                        guest.mapped = Some(instance.evict().context("eviction did not retain the mapping")?);
                    }
                    rows.push(serde_json::json!({"guest":guest.id,"activation_ms":activation_ms,"first_ms":first_ms,"second_ms":second_ms,"penalty_ms":first_ms-second_ms}));
                }
                Ok(rows)
            })
        }).collect();
        let mut rows = Vec::new();
        for task in tasks {
            rows.extend(
                task.join()
                    .map_err(|_| anyhow::anyhow!("measurement worker panicked"))??,
            );
        }
        Ok(rows)
    })
}

pub(super) fn measure() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let storage = Path::new(args.get(1).context("supply an owned output directory")?);
    let count: usize = args
        .get(2)
        .context("supply the unique guest count")?
        .parse()?;
    ensure!(count > 0, "guest count must be positive");
    std::fs::create_dir_all(storage)?;
    let engine = WasmSandbox::new(SandboxProfile::default())?;
    let mut guests = templates(&engine, count, storage)?;
    let baseline = memory()?;
    let cold = run(&engine, &mut guests, false, 64)?;
    let before_mapping = memory()?;
    let start = Instant::now();
    for guest in &mut guests {
        guest.mapped = engine.map_activation(
            &guest.template,
            isoplane_contracts::config::GuestMemoryBytes::new(128 << 20)?,
        )?;
    }
    let mapping_ms = start.elapsed().as_secs_f64() * 1000.;
    let mapped = memory()?;
    let retained = run(&engine, &mut guests, true, 64)?;
    let evicted = memory()?;
    let repeated = run(&engine, &mut guests, true, 64)?;
    let repeated_memory = memory()?;
    std::fs::write(
        storage.join("results.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "guests":count,"concurrency":64,"baseline":baseline,"before_mapping":before_mapping,"mapped":mapped,
            "mapping_ms":mapping_ms,"cold":cold,"retained":retained,"evicted":evicted,"repeated":repeated,"repeated_memory":repeated_memory,
        }))?,
    )?;
    Ok(())
}
