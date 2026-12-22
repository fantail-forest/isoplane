use isoplane_contracts::config::AppManifest;
use isoplane_contracts::identity::RuntimeVersion;
use isoplane_sandbox::wasm_sandbox::AdmissionError;
use isoplane_sandbox::wasm_sandbox::{ModuleInput, ValidationReport, WasmSandbox};

fn self_contained(app: &AppManifest, wasm: &[u8]) -> Result<ValidationReport, AdmissionError> {
    WasmSandbox::check_application(&ModuleInput::new(wasm), &RuntimeVersion::RawWasm, app)
}

fn shared_runtime(
    app: &AppManifest,
    input: &ModuleInput,
) -> Result<ValidationReport, AdmissionError> {
    WasmSandbox::check_application(
        input,
        &RuntimeVersion::SharedRuntime {
            sdk_version: "1.0.0".into(),
        },
        app,
    )
}

fn app_wat() -> &'static str {
    r#"(module
      (import "isoplane" "http_fetch" (func (param i32 i32) (result i64)))
      (memory (export "memory") 256 2048)
      (func (export "isoplane_initialize") (result i64) i64.const 0)
      (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 0)
      (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 1)
      (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 1))"#
}

fn manifest(name: &str) -> AppManifest {
    AppManifest {
        guest_memory_bytes: None,
        resource_limits: Default::default(),
        validation_limits: Default::default(),
        name: name.into(),
        bindings: Default::default(),
    }
}

#[test]
fn admission_records_the_initialization_entry() {
    let wasm = wat::parse_str(app_wat()).unwrap();
    let report = self_contained(&manifest("shop"), &wasm).unwrap();
    assert!(report.has_initialize());
}

#[test]
fn an_undeclared_import_is_rejected_by_both_admission_paths() {
    let wasm = wat::parse_str(app_wat().replace(
        "\"isoplane\" \"http_fetch\"",
        "\"wasi_snapshot_preview1\" \"fd_write\"",
    ))
    .unwrap();
    let manifest = manifest("rejected");
    for result in [
        self_contained(&manifest, &wasm),
        shared_runtime(&manifest, &ModuleInput::new(&wasm)),
    ] {
        assert!(matches!(result, Err(AdmissionError::Rejected(violations))
            if violations.iter().any(|v| v.code == isoplane_sandbox::wasm_sandbox::ViolationCode::V1UndeclaredImport)));
    }
}

#[test]
fn a_module_without_an_initializer_is_admitted_without_inventing_one() {
    let wasm = wat::parse_str(
        r#"(module
      (memory (export "memory") 17 2048)
      (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 0)
      (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 1)
      (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 1))"#,
    )
    .unwrap();
    let report = self_contained(&manifest("tiny"), &wasm).unwrap();
    assert!(!report.has_initialize());
}

#[test]
fn the_compressed_module_budget_accepts_the_exact_boundary() {
    let wasm = wat::parse_str(app_wat()).unwrap();
    let size = zstd::encode_all(wasm.as_slice(), 19).unwrap().len() as u64;
    let mut app = manifest("bounded");
    use isoplane_sandbox::wasm_sandbox::{
        AdmissionFault, ModuleProfile, ModulePurpose, SandboxProfile,
    };
    let sandbox = std::sync::Arc::new(
        WasmSandbox::new(SandboxProfile {
            pooling: false,
            ..Default::default()
        })
        .unwrap(),
    );
    let input = ModuleInput::new(&wasm);
    let admit = |app: &AppManifest| {
        sandbox.admit_module(
            input.clone(),
            &ModuleProfile::for_application(
                RuntimeVersion::RawWasm,
                app,
                ModulePurpose::Application,
            ),
        )
    };
    app.resource_limits.module_bytes_compressed = Some(size);
    let accepted = admit(&app).expect("the exact compressed size fits");

    // A compiled whole image also has to match the new deployment.
    use isoplane_sandbox::wasm_sandbox::{ApplicationBundle, ApplicationPlan};
    let code = sandbox.compile_fixture(accepted.compiler_input()).unwrap();
    let base = sandbox.whole_application(accepted, code, true).unwrap();
    let prepare = |app: &AppManifest| {
        let bundle = ApplicationBundle::new(
            input.clone(),
            sandbox.configuration(),
            RuntimeVersion::RawWasm,
            app,
            Default::default(),
            None,
            Default::default(),
        );
        ApplicationPlan::new(bundle, base.clone(), Default::default()).admit(Default::default())
    };
    assert!(prepare(&app).is_ok());

    // A second deployment may impose a tighter budget on the same module.
    app.resource_limits.module_bytes_compressed = Some(size - 1);
    assert!(
        matches!(admit(&app),Err(AdmissionFault::Size(AdmissionError::TooLarge{size:actual,limit}))
        if actual == size && limit == size - 1),
        "the second admission must reapply the size budget"
    );
    assert!(
        prepare(&app).is_err(),
        "a cached whole application must respect the new size budget"
    );
}

#[test]
fn shared_runtime_admission_allows_wasm32_memory_without_charging_its_size_to_the_app() {
    let wasm = wat::parse_str(app_wat().replace("256 2048", "256 65536")).unwrap();
    let mut app = manifest("shared");
    app.resource_limits.module_bytes_compressed = Some(1);
    let input = ModuleInput::new(&wasm);
    assert!(shared_runtime(&app, &input).is_ok());
    assert!(
        matches!(self_contained(&app, &wasm), Err(AdmissionError::Rejected(violations))
        if violations.iter().any(|v| v.code == isoplane_sandbox::wasm_sandbox::ViolationCode::V3MemoryShape))
    );
    // The same staged bytes must be checked again for a tighter deployment.
    app.validation_limits.max_functions = 1;
    assert!(matches!(
        shared_runtime(&app, &input),
        Err(AdmissionError::Rejected(_))
    ));
}
