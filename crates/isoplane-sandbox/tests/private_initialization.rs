//! Only the originating attempt may resume a private store.
mod common;
use common::{guest, test_engine, DONE};
use isoplane_contracts::guest::result::ResultRecord;
use {
    isoplane_sandbox::wasm_sandbox::api::ApplicationInitialization,
    isoplane_sandbox::wasm_sandbox::api::ApplicationSource,
    isoplane_sandbox::wasm_sandbox::api::CaptureError,
    isoplane_sandbox::wasm_sandbox::api::InitializationStep,
    isoplane_sandbox::wasm_sandbox::api::InitializationTurn,
    isoplane_sandbox::wasm_sandbox::api::PreparationId,
    isoplane_sandbox::wasm_sandbox::image::capture::Initializing,
    isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    isoplane_sandbox::wasm_sandbox::Completion, isoplane_sandbox::wasm_sandbox::InstanceStore,
    isoplane_sandbox::wasm_sandbox::RemainingBudget, isoplane_sandbox::wasm_sandbox::WasmSandbox,
};

fn private(engine: &WasmSandbox, body: &str) -> (PreparationId, InstanceStore<Initializing>) {
    let wasm = guest(
        4,
        "",
        &format!(r#"(func (export "isoplane_initialize") (result i64) {body})"#),
        DONE,
        DONE,
    );
    let code = engine.load_template(&wasm).unwrap();
    let identity = PreparedIdentity {
        input_hash: code.identity().0,
        runtime_profile: [0; 32],
        initialization_hash: [0; 32],
    };
    let owner = PreparationId::issue().unwrap();
    let store = engine
        .begin_initialization(
            ApplicationInitialization {
                source: ApplicationSource::Whole(code),
                files: Default::default(),
                settings: Default::default(),
                io: None,
                identity,
                memory_limit: 4 * 65536,
                log_bytes: 0,
            },
            owner,
        )
        .unwrap();
    (owner, store)
}

#[test]
fn a_late_initializer_wake_cannot_enter_the_next_attempt() {
    let engine = test_engine();
    let old = PreparationId::issue().unwrap();
    let (current, mut store) = private(&engine, "i64.const 1");
    assert_ne!(old, current);
    let report = engine
        .initialize(
            &mut store,
            InitializationStep::Application,
            RemainingBudget::default(),
        )
        .unwrap();
    assert_eq!(report.completion, Completion::Parked);
    let result = ResultRecord::Ok(vec![]);
    let wake = InitializationStep::Resume {
        owner: old,
        operation: 1,
        result: &result,
    };
    assert!(matches!(
        engine.initialize(&mut store, wake, RemainingBudget::default()),
        Err(CaptureError::InvalidRequest(_))
    ));
    assert!(
        store.turn().is_err(),
        "a failed initializer must not be reusable"
    );
}

#[test]
fn a_completed_initializer_does_not_authorize_capture_before_collection() {
    let engine = test_engine();
    let (_, mut store) = private(&engine, "i64.const 0");
    let report = engine
        .initialize(
            &mut store,
            InitializationStep::Application,
            RemainingBudget::default(),
        )
        .unwrap();
    assert_eq!(report.completion, Completion::Done);
    assert_eq!(store.turn().unwrap(), InitializationTurn::Collect);
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        engine.capture(store, dir.path()),
        Err(CaptureError::InvalidRequest(_))
    ));
}

#[test]
fn exhausted_budgets_are_checked_before_guest_entry_in_wall_then_occupancy_order() {
    let engine = test_engine();
    for wall in [0, 100] {
        let (_, mut store) = private(&engine, "unreachable");
        let budget = RemainingBudget {
            occupancy_ms: 1,
            spent_ns: 1_000_000,
            slice_wall_ms_cap: wall,
        };
        let failure = engine
            .initialize(&mut store, InitializationStep::Application, budget)
            .unwrap_err();
        match wall {
            0 => assert!(matches!(failure, CaptureError::Deadline)),
            _ => assert!(matches!(failure, CaptureError::Budget { completion: None })),
        }
    }
}

#[test]
fn an_initialized_state_can_be_restored_more_than_once_without_sharing_mutations() {
    use isoplane_sandbox::wasm_sandbox::StoreBackend;
    let engine = test_engine();
    let (_, mut store) = private(&engine, "i32.const 32 i32.const 7 i32.store8 i64.const 0");
    for step in [InitializationStep::Application, InitializationStep::Collect] {
        engine
            .initialize(&mut store, step, RemainingBudget::default())
            .unwrap();
    }
    let storage = tempfile::tempdir().unwrap();
    let capture = engine.capture(store, storage.path()).unwrap();
    let mut first = common::activate(&engine, capture.restored());
    assert_eq!(first.memory()[32], 7);
    first.memory()[32] = 31;
    let mut second = common::activate(&engine, capture.restored());
    assert_eq!(second.memory()[32], 7);
    assert_eq!(first.memory()[32], 31);
}
