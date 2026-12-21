use super::{get, guest_with_functions, manifest, serve, ResponseHead, StandaloneFixture};
use crate::common::{bare_config as config, preparation::Guest};
use isoplane_contracts::capacity::{
    CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
};
use isoplane_local::{
    artifacts::BundleError,
    catalog::{InputError, InstallationError},
};
use isoplane_providers::application_secret_source::SettingsSnapshot;
use isoplane_standalone::testing::{DeployError, InitializationFailure};
use std::sync::Arc;

struct Refusal;
#[async_trait::async_trait]
impl ExecutionCapacity for Refusal {
    async fn reserve(
        &self,
        _: CapacityRequest,
        _: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        Err(CapacityError::Stopped)
    }
}

fn snapshot() -> SettingsSnapshot {
    SettingsSnapshot::freeze(
        "acme",
        isoplane_contracts::identity::Revision::new("quotes", "v1"),
        Default::default(),
        vec![],
    )
    .unwrap()
}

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
        isoplane_local::settings::ValidatedSources::new(&cfg.owner, &cfg.application_settings)
            .unwrap(),
    );
    let snapshot = source
        .freeze(&revision)
        .unwrap()
        .snapshot(&revision)
        .await
        .expect("preparation selection");
    let node = StandaloneFixture::build(cfg).expect("real node");
    let wasm = guest_with_functions(
        &ResponseHead {
            status: 200,
            headers: vec![],
            body: b"prepared deployment".to_vec(),
            streaming: false,
        },
        &format!(
            r#"(import "isoplane" "runtime_config_get" (func $settings (param i32 i32) (result i32)))
        ;; This counter starts private. Snapshot instrumentation must preserve it.
        (global $initializations (mut i32) (i32.const 0))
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
    std::fs::write(settings_file.path(), br#"{"key":"private-second"}"#)
        .expect("source changes before registration");
    let (installed, report) = node
        .prepare_fixture(
            &manifest("quotes"),
            Guest::from(&wasm).package(),
            snapshot.clone(),
            None,
        )
        .await
        .expect("prepare with the first snapshot");
    assert!(report.stages.prepared_encoding_ms.is_some());
    let receipt = installed.receipt().clone();
    node.install_application("acme", installed)
        .await
        .expect("actual registration");
    crate::common::preparation::route(&node, "quotes", receipt.revision().version.as_str());
    let (duplicate, _) = node
        .prepare_fixture(
            &manifest("quotes"),
            Guest::from(&wasm).package(),
            snapshot,
            None,
        )
        .await
        .expect("duplicate candidate");
    assert!(
        node.install_application("acme", duplicate).await.is_err(),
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
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preparation_refusal_reaches_the_caller_without_publishing_artifacts() {
    let directory = crate::common::private_directory().expect("owned node files");
    let node = StandaloneFixture::build(config(directory.path())).expect("real node");
    let wasm = super::guest(&ResponseHead {
        status: 200,
        headers: vec![],
        body: b"must not deploy".to_vec(),
        streaming: false,
    });
    let failure = node
        .prepare_fixture(
            &manifest("quotes"),
            Guest::from(wasm).package(),
            snapshot(),
            Some(Arc::new(Refusal)),
        )
        .await
        .err()
        .expect("required preparation refusal must terminate deployment");
    assert!(matches!(failure,DeployError::Preparation{initialization:InitializationFailure::Capacity(CapacityError::Stopped),..}),
        "the selected capacity provider's typed refusal must reach the deployment caller: {failure}");
    let registry = directory.path().join("registry");
    for item in std::fs::read_dir(registry).unwrap() {
        assert_eq!(
            item.unwrap().file_name(),
            "store.lock",
            "refused preparation must not publish artifacts"
        );
    }
    isoplane_test_support::assert_empty_directory(
        &directory.path().join("selected"),
        "refused preparation must not select a deployment",
    );
    tokio::task::spawn_blocking(move || drop(node))
        .await
        .expect("node shutdown");
}

#[tokio::test]
async fn source_admission_rejects_invalid_input_before_calling_preparation() {
    let directory = crate::common::private_directory().expect("owned registry");
    let node = StandaloneFixture::build(config(directory.path())).expect("real node");
    let failure = node
        .prepare_fixture(
            &manifest("quotes"),
            Guest::from(b"not wasm".as_slice()).package(),
            snapshot(),
            Some(Arc::new(Refusal)),
        )
        .await
        .err()
        .expect("invalid source must fail admission");
    assert!(
        matches!(
            failure,
            DeployError::Stage(InstallationError::Inputs(InputError::Package(
                BundleError::Admission(isoplane_sandbox::wasm_sandbox::AdmissionError::Rejected(_))
            )))
        ),
        "source rejection must happen before the provider can refuse preparation: {failure}"
    );
    tokio::task::spawn_blocking(move || drop(node))
        .await
        .expect("node shutdown");
}

#[tokio::test]
async fn forbidden_initialization_preserves_the_import_and_completion_without_guest_output() {
    let dir = crate::common::private_directory().unwrap();
    let node = StandaloneFixture::build(config(dir.path())).unwrap();
    let wasm = guest_with_functions(
        &ResponseHead {
            status: 200,
            headers: vec![],
            body: vec![],
            streaming: false,
        },
        r#"(import "isoplane" "log_emit" (func $log (param i32 i32 i32)))
            (import "isoplane" "future_cancel" (func $cancel (param i64)))
            (data (i32.const 2048) "private-text")
            (func (export "isoplane_initialize") (result i64)
                (call $log (i32.const 1) (i32.const 2048) (i32.const 12))
                (call $cancel (i64.const 1)) i64.const 0)"#,
        "",
    );
    let error = node
        .prepare_fixture(
            &manifest("quotes"),
            Guest::from(wasm).package(),
            snapshot(),
            None,
        )
        .await
        .err()
        .expect("forbidden import must fail");
    assert!(!format!("{error:?} {error:#}").contains("private-text"));
    let DeployError::Preparation {
        failure,
        initialization,
    } = error
    else {
        panic!("wrong failure: {error}")
    };
    assert_eq!(
        failure.phase,
        isoplane_contracts::lifecycle::PreparationPhase::Preinit
    );
    assert!(failure.stages.preinit_ms.is_none() && failure.stages.publish_ms.is_none());
    assert!(matches!(initialization,InitializationFailure::Forbidden{
        import,completion:isoplane_sandbox::wasm_sandbox::Completion::Trapped
    } if import=="future_cancel"));
    tokio::task::spawn_blocking(move || drop(node))
        .await
        .unwrap();
}
