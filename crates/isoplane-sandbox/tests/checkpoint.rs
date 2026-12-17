#![cfg(target_os = "linux")]

use std::path::Path;

use isoplane_contracts::guest::invocation::{DispatchKind, DispatchRecord};
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_sandbox::wasm_sandbox::image::checkpoint::backing::{
    LocalSnapshotStorage, SnapshotBytes, SnapshotStorage,
};
use isoplane_sandbox::wasm_sandbox::image::checkpoint::codec::{
    save, size_bound, Snapshot, SnapshotShape,
};
use isoplane_sandbox::wasm_sandbox::image::checkpoint::Binding;
use isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity;
use isoplane_sandbox::wasm_sandbox::{
    Completion, GuestImport, PlatformServices, RemainingBudget, SandboxProfile, StoreBackend,
    TemplateImage, WasmSandbox,
};

struct NoImports;
impl PlatformServices for NoImports {
    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn slice_clock_ms(&self) -> u64 {
        0
    }
    fn call_future(&mut self, call: GuestImport<'_>) -> u64 {
        panic!("unexpected {call:?}")
    }
    fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        panic!("unexpected {call:?}")
    }
}

fn template(engine: &WasmSandbox, directory: &Path) -> TemplateImage {
    let wasm = wat::parse_str(
        r#"(module
        (memory (export "memory") 1 2)
        (global $phase (export "phase") (mut i32) (i32.const 0))
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
        (func (export "isoplane_initialize") (result i64) i64.const 0)
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            (if (i32.ne (memory.grow (i32.const 1)) (i32.const 1)) (then unreachable))
            (i32.store (i32.const 131068) (i32.const 305419896))
            (global.set $phase (i32.const 1))
            i64.const 1)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64)
            (if (i32.ne (global.get $phase) (i32.const 1)) (then unreachable))
            (if (i32.ne (memory.size) (i32.const 2)) (then unreachable))
            (if (i32.ne (i32.load (i32.const 131068)) (i32.const 305419896)) (then unreachable))
            i64.const 0))"#,
    )
    .unwrap();
    let source = engine.load_layer_source(&wasm).unwrap();
    let mut initializer = engine.open_fixture(&source, Box::new(NoImports)).unwrap();
    assert_eq!(
        initializer
            .run_initialize(RemainingBudget::default())
            .completion,
        Completion::Done
    );
    let product = engine
        .prepare_runtime_baseline(
            &source,
            &mut initializer,
            PreparedIdentity {
                input_hash: [1; 32],
                runtime_profile: [2; 32],
                initialization_hash: [3; 32],
            },
            Default::default(),
        )
        .unwrap();
    engine
        .load_prepared_product_in(&product, directory)
        .unwrap()
}

#[test]
fn a_disk_delta_restores_the_final_grown_page_and_globals_into_retained_and_fresh_mappings() {
    let ceiling_bytes = 2 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64;
    let engine = WasmSandbox::new(SandboxProfile {
        max_instances: 2,
        max_memory_bytes: ceiling_bytes,
        guard_size_bytes: 2 << 20,
        ..Default::default()
    })
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let template = template(&engine, directory.path());
    let mut instance = Box::new(engine.open_fixture(&template, Box::new(NoImports)).unwrap());
    let request = DispatchRecord {
        dispatch_id: 1,
        kind: DispatchKind::Background,
        cancel_future: 0,
        occupancy_budget_ms: 30_000,
        pending_futures_limit: 1,
        now_ms: 1,
    };
    assert_eq!(
        instance
            .dispatch(&request, RemainingBudget::default())
            .completion,
        Completion::Parked
    );
    let address = instance.memory().as_ptr();
    let capacity = size_bound(SnapshotShape {
        max_memory_bytes: ceiling_bytes,
        mutable_globals: template.mutable_global_count(),
    })
    .unwrap();
    let storage = LocalSnapshotStorage::new(directory.path()).unwrap();
    let mut reservation = storage.reserve(SnapshotBytes(capacity)).unwrap();
    let binding = Binding::new(template.identity(), isoplane_contracts::guest::ABI_REV);
    let image = instance.capture_mutable_state().unwrap();
    let changed = instance.changed_ranges();
    save(
        reservation.as_mut(),
        binding,
        image,
        instance.memory(),
        &template.memory_image_arc(),
        changed.as_deref(),
    )
    .unwrap();
    let dormant = instance
        .evict()
        .expect("a parked Linux pooled layer retains its mappings");
    let mut retained = dormant.activate(Box::new(NoImports)).unwrap();
    assert_eq!(retained.memory().as_ptr(), address);
    let mut fresh = engine.open_fixture(&template, Box::new(NoImports)).unwrap();
    for target in [
        retained.as_mut(),
        &mut fresh as &mut (dyn StoreBackend + Send),
    ] {
        let snapshot = Snapshot::open(reservation.as_mut(), binding).unwrap();
        target.restore_mutable_state(snapshot.image()).unwrap();
        snapshot
            .apply(reservation.as_mut(), target.memory())
            .unwrap();
        assert_eq!(
            target
                .wake(1, 1, &ResultRecord::Ok(vec![]), RemainingBudget::default())
                .completion,
            Completion::Done
        );
    }
}
