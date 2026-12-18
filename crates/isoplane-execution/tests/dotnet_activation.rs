use isoplane_harness::execution;
use isoplane_harness::logging::GuestLogs;

use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::{testing::RequestRoute, ExecutionEngine};
use isoplane_providers::application_secret_source::GuestSettings;
use isoplane_sandbox::wasm_sandbox::testing::ActivationImage;
use isoplane_sandbox::wasm_sandbox::{GuestFile, GuestFiles, WasmSandbox};
use std::sync::Arc;
use std::time::Duration;

fn activation_executor(settings: &[u8]) -> (Arc<ExecutionEngine>, Revision) {
    let engine = Arc::new(
        WasmSandbox::new(isoplane_fixtures::engine_config(4))
            .expect("the managed activation engine must start"),
    );
    let module = Revision::new("managed-activation", "v1");
    let files = isoplane_fixtures::managed_probe("isoplane_guest_dotnet_activation")
        .into_iter()
        .map(|file| GuestFile {
            path: file.path,
            bytes: file.bytes.into(),
            modified_ns: 0,
        })
        .collect();
    let template = isoplane_fixtures::load_compiled_runtime(&engine)
        .with_application_files(GuestFiles::new(files).expect("valid activation package files"))
        .expect("bind the managed activation probe");
    let activator = ActivationImage::new(engine, template, module.clone());
    let executor = execution::start_resolving(
        isoplane_harness::fakes::execution_config("managed-activation"),
        "93.184.216.34:80",
    )
    .0;
    // The fixture initializes before its first dispatch and reads the
    // configuration registered with the template.
    let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
        "tenant",
        module.clone(),
        GuestSettings::from_json(settings).unwrap(),
        vec![],
    )
    .unwrap()
    .authorize("tenant", &module)
    .unwrap();
    executor
        .register_with_grant(
            "tenant",
            Arc::new(activator),
            execution::manifest("managed-activation"),
            grant,
        )
        .expect("the activation fixture must receive its settings");
    (executor, module)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interpreted_activation_awaits_its_timer_before_dispatch_and_does_not_repeat() {
    let (executor, module) =
        activation_executor(br#"{"activation-timer":"enabled","probe":"unprepared"}"#);
    let mut first_instance = None;
    for _ in 0..2 {
        let request = HttpRequest {
            method: "GET".into(),
            url: "https://activation.test/activations".into(),
            path: "/activations".into(),
            query: vec![],
            headers: vec![],
        };
        let response = executor
            .dispatch(
                &module,
                RequestRoute::Handler {
                    route: "/activations".into(),
                },
                executor.http_record(&module, request),
                Duration::from_secs(60),
            )
            .await
            .expect("the asynchronous activation timer must permit dispatch to finish");
        assert_eq!(
            response.status,
            200,
            "activation must complete successfully: {response:?}; logs: {:?}",
            executor
                .slot(response.instance)
                .map(|slot| slot.test_context().logs())
        );
        assert_eq!(
            response.body.as_ref(),
            b"1",
            "the request must observe exactly one completed activation after its timer"
        );
        assert_eq!(
            *first_instance.get_or_insert(response.instance),
            response.instance,
            "both requests must exercise the same activated instance"
        );
        tokio::time::timeout(Duration::from_secs(60), async {
            while executor.idle_instances(&module) != Some(1) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the activated guest must return to the reuse pool");
    }
    executor.shutdown_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_activation_discards_the_instance_before_another_request() {
    let (executor, module) = activation_executor(
        br#"{"activation-timer":"enabled","activation-failure":"enabled","probe":"unprepared"}"#,
    );
    let mut previous = None;
    for _ in 0..2 {
        let request = HttpRequest {
            method: "GET".into(),
            url: "https://activation.test/activations".into(),
            path: "/activations".into(),
            query: vec![],
            headers: vec![],
        };
        let result = executor
            .dispatch(
                &module,
                RequestRoute::Handler {
                    route: "/activations".into(),
                },
                executor.http_record(&module, request),
                Duration::from_secs(60),
            )
            .await
            .expect("a failed activation must terminate its request");
        assert_eq!(result.status, 500);
        assert_eq!(
            result.completion,
            isoplane_sandbox::wasm_sandbox::Completion::Trapped
        );
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if executor.slot(result.instance).is_none() {
                    break;
                }
                assert_ne!(
                    executor.idle_instances(&module),
                    Some(1),
                    "a failed activation must not return to the reuse pool"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed activation must release its instance");
        assert_ne!(previous, Some(result.instance));
        previous = Some(result.instance);
    }
    executor.shutdown_blocking();
}
