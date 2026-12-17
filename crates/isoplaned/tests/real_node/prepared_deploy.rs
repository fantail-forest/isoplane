struct Refusal;
#[async_trait::async_trait]
impl isoplane_prepare::Preparation for Refusal {
    async fn prepare(
        &self,
        _request: &isoplane_prepare::BuildRequest,
        _cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::image::capture::CaptureOutput,
        isoplane_prepare::PrepareError,
    > {
        Err(isoplane_prepare::PrepareError::Cancelled)
    }

    async fn prepare_runtime_baseline(
        &self,
        _request: &isoplane_sandbox::wasm_sandbox::image::runtime::BaselineRequest,
        _cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::image::capture::CaptureOutput,
        isoplane_prepare::PrepareError,
    > {
        Err(isoplane_prepare::PrepareError::Cancelled)
    }

    async fn prepare_over(
        &self,
        _baseline: &isoplane_sandbox::wasm_sandbox::image::runtime::PublishedBaseline,
        _request: &isoplane_prepare::BuildRequest,
        _cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::image::capture::CaptureOutput,
        isoplane_prepare::PrepareError,
    > {
        Err(isoplane_prepare::PrepareError::Cancelled)
    }
}

use super::{get, guest_with_functions, manifest, serve, Node, ResponseHead};
use crate::common::bare_config as config;
use isoplane_contracts::identity::DeploymentId;
use isoplane_contracts::identity::RuntimeVersion;
use isoplane_providers::application_metadata_source::PreparationScope;
use isoplaned::deploy::PreparationContext;

#[tokio::test(flavor = "multi_thread")]
async fn prepared_deployment_serves_initialized_state_without_repeating_initialization() {
    let directory = crate::common::private_directory().expect("owned node files");
    use isoplane_providers::application_secret_source::ApplicationSecretSource;
    let settings_file = tempfile::NamedTempFile::new_in(directory.path()).expect("private source");
    let first = br#"{"key":"private-first"}"#;
    std::fs::write(settings_file.path(), first).expect("initial source");
    let mut cfg = config(directory.path());
    cfg.application_settings
        .push(isoplane_local::settings::ApplicationSettings {
            application: "quotes".into(),
            configuration_file: Some(settings_file.path().to_owned()),
            allowed_destinations: Vec::new(),
        });
    let revision = isoplane_contracts::identity::Revision::new("quotes", "v1");
    let source = isoplane_local::catalog::DeploymentInstallation::configured(
        &cfg.owner,
        cfg.application_settings.clone(),
    )
    .unwrap();
    let snapshot = source
        .freeze(&revision)
        .unwrap()
        .snapshot(&revision)
        .await
        .expect("preparation selection");
    let node = Node::build(cfg).expect("real node");
    let cells = node.execution.clone();
    let wasm = guest_with_functions(
        &ResponseHead {
            status: 200,
            headers: vec![],
            body: b"prepared deployment".to_vec(),
            streaming: false,
        },
        &format!(
            r#"(import "isoplane" "runtime_config_get" (func $settings (param i32 i32) (result i32)))
        (global $initializations (export "initializations") (mut i32) (i32.const 0))
        (func (export "isoplane_initialize") (result i64)
            (global.set $initializations (i32.add (global.get $initializations) (i32.const 1)))
            (if (i32.ne (call $settings (i32.const 8192) (i32.const 1024)) (i32.const {})) (then unreachable))
            (i32.store (i32.const 64) (i32.const 123)) i64.const 0)"#,
            first.len()
        ),
        &format!(
            r#"(if (i32.ne (global.get $initializations) (i32.const 1)) (then unreachable))
        (if (i32.ne (i32.load (i32.const 64)) (i32.const 123)) (then unreachable))
        (if (i32.ne (call $settings (i32.const 8192) (i32.const 1024)) (i32.const {})) (then unreachable))"#,
            first.len()
        ),
    );
    let provider = crate::common::preparation::provider(&node.cfg);
    let engine = node.execution.engine();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let context = PreparationContext {
        network: crate::common::preparation::network("acme", &manifest("quotes")),
        settings: snapshot,
        application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem::default(),
        engine,
        provider: &provider,
        runtime: RuntimeVersion::RawWasm,
        occupancy_ms: 1000,
        wall_ms: 5000,
        log_bytes: 1024,
        cancellation: &cancellation,
    };
    std::fs::write(settings_file.path(), br#"{"key":"private-second"}"#)
        .expect("source changes before registration");
    let deployed = cells
        .deployer
        .prepare_application(
            &manifest("quotes"),
            &wasm,
            &PreparationScope {
                version: DeploymentId("v1".into()),
                tenant: "acme".into(),
            },
            &context,
        )
        .await
        .expect("prepared deployment through actual cell registration");
    assert!(deployed
        .stages
        .iter()
        .any(|stage| stage.name == "prepared_encoding"));
    let (installed, _, _) = deployed.into_application();
    let receipt = installed.receipt.clone();
    cells
        .install_application("acme", installed)
        .await
        .expect("actual registration");
    crate::common::preparation::route(&node, "quotes", &receipt.version);
    let duplicate = cells
        .deployer
        .prepare_application(
            &manifest("quotes"),
            &wasm,
            &PreparationScope {
                version: DeploymentId("v1".into()),
                tenant: "acme".into(),
            },
            &context,
        )
        .await
        .expect("duplicate candidate");
    assert!(
        cells
            .install_application("acme", duplicate.into_application().0)
            .await
            .is_err(),
        "existing captured state refuses replacement under the same deployment identity"
    );
    let rig = serve(node, directory).await;
    let response = get(rig.proxy, "quotes.isoplane.dev", "/").await;
    assert_eq!(
        response.status,
        hyper::StatusCode::OK,
        "a once-initialized guest must serve through the real proxy"
    );
    assert_eq!(
        response.body, "prepared deployment",
        "the installed artifact must retain the guest response"
    );
    drop(cells);
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preparation_refusal_reaches_the_caller_without_publishing_artifacts() {
    let directory = crate::common::private_directory().expect("owned node files");
    let node = Node::build(config(directory.path())).expect("real node");
    let cells = node.execution.clone();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let engine = node.execution.engine();
    let context = PreparationContext {
        network: crate::common::preparation::network("acme", &manifest("quotes")),
        settings: isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            "acme",
            isoplane_contracts::identity::Revision::new("quotes", "v1"),
            Default::default(),
            vec![],
        )
        .unwrap(),
        application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem::default(),
        engine,
        provider: &Refusal,
        runtime: RuntimeVersion::RawWasm,
        occupancy_ms: 1000,
        wall_ms: 5000,
        log_bytes: 1024,
        cancellation: &cancellation,
    };
    let wasm = super::guest(&ResponseHead {
        status: 200,
        headers: vec![],
        body: b"must not deploy".to_vec(),
        streaming: false,
    });
    let error = cells
        .deployer
        .prepare_application(
            &manifest("quotes"),
            &wasm,
            &PreparationScope {
                version: DeploymentId("v1".into()),
                tenant: "acme".into(),
            },
            &context,
        )
        .await
        .err()
        .expect("required preparation refusal must terminate deployment");
    assert!(
        matches!(
            error.downcast_ref::<isoplane_prepare::PrepareError>(),
            Some(isoplane_prepare::PrepareError::Cancelled)
        ),
        "the selected provider's typed refusal must reach the deployment caller"
    );
    isoplane_test_support::assert_empty_directory(
        &directory.path().join("registry"),
        "refused preparation must not publish artifacts",
    );
    drop(cells);
    tokio::task::spawn_blocking(move || drop(node))
        .await
        .expect("node shutdown");
}

#[tokio::test]
async fn source_admission_rejects_invalid_input_before_calling_preparation() {
    let directory = crate::common::private_directory().expect("owned registry");
    let deployer = isoplaned::deploy::Deployer::open(directory.path()).expect("registry");
    let engine = isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
        isoplane_sandbox::wasm_sandbox::SandboxProfile {
            max_instances: 4,
            max_memory_bytes: 4 << 20,
            ..Default::default()
        },
    )
    .expect("engine");
    let cancellation = tokio_util::sync::CancellationToken::new();
    let context = PreparationContext {
        network: crate::common::preparation::network("acme", &manifest("quotes")),
        settings: isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            "acme",
            isoplane_contracts::identity::Revision::new("quotes", "v1"),
            Default::default(),
            vec![],
        )
        .unwrap(),
        application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem::default(),
        engine: &engine,
        provider: &Refusal,
        runtime: RuntimeVersion::RawWasm,
        occupancy_ms: 1000,
        wall_ms: 5000,
        log_bytes: 1024,
        cancellation: &cancellation,
    };
    let error = deployer
        .prepare_application(
            &manifest("quotes"),
            b"not wasm",
            &PreparationScope {
                version: DeploymentId("v1".into()),
                tenant: "acme".into(),
            },
            &context,
        )
        .await
        .err()
        .expect("invalid source must fail admission");
    assert!(
        matches!(
            error.downcast_ref::<isoplane_sandbox::wasm_sandbox::admission::AdmissionError>(),
            Some(isoplane_sandbox::wasm_sandbox::admission::AdmissionError::Rejected(_))
        ),
        "source rejection must happen before the provider can return its cancellation error"
    );
}
