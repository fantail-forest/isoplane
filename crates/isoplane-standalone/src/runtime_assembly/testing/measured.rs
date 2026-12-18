use super::StandaloneFixture;
use isoplane_harness::fakes::{FakeActivator, FakeBehaviour};
use std::sync::Arc;
use std::time::Duration;
use {
    isoplane_contracts::identity::Revision, isoplane_sandbox::wasm_sandbox::testing::InstanceSource,
};

pub(crate) fn server() -> (tempfile::TempDir, Arc<StandaloneFixture>) {
    let mut builder = tempfile::Builder::new();
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir().expect("private node directory");
    let mut config = crate::configuration::CommandInputs::from_toml(include_str!(
        "../../../tests/fixtures/node.toml"
    ))
    .expect("small test engine");
    config.data_dir = directory.path().to_owned();
    config.host.execution = isoplane_harness::fakes::execution_config("metrics");
    config.host.execution.breaker.kill_threshold = 1;
    let fixture = StandaloneFixture::build(config).expect("measured test server");
    (directory, fixture)
}

pub(crate) fn register(
    engine: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    behaviour: FakeBehaviour,
) -> Revision {
    register_version(engine, "v1", behaviour)
}

pub(crate) fn register_version(
    engine: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    version: &str,
    behaviour: FakeBehaviour,
) -> Revision {
    let activator = Arc::new(FakeActivator::named(
        Revision::new("app", version),
        behaviour,
    ));
    let module = activator.module().clone();
    engine
        .register_module(
            "owner",
            activator,
            toml::from_str("name='app'\nguest_memory_bytes=134217728")
                .expect("manifest within the test server memory limit"),
        )
        .expect("registered module");
    module
}

pub(crate) fn dispatch(
    engine: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    module: &Revision,
) -> isoplane_execution::execution_engine::testing::InvocationReply {
    let request = isoplane_contracts::guest::HttpRequest {
        method: "GET".into(),
        url: "http://app.example/".into(),
        path: "/".into(),
        query: vec![],
        headers: vec![],
    };
    engine
        .dispatch_blocking(
            module,
            isoplane_execution::execution_engine::testing::RequestRoute::Handler {
                route: "/".into(),
            },
            engine.http_record(module, request),
            Duration::from_secs(10),
        )
        .expect("dispatch result")
}
