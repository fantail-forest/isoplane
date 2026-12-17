use std::sync::Arc;

use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::{ExecutionConfig, ExecutionEngine};
use isoplane_harness::fakes::*;

mod common;
use common::manifest;

struct Rig {
    cell: Arc<ExecutionEngine>,
}

fn rig(cfg: ExecutionConfig) -> Rig {
    let (cell, _fetcher) = common::rig_resolving(cfg, "93.184.216.34:80");
    Rig { cell }
}

#[test]
fn runtime_configuration_requires_the_registered_module_owner() {
    use {
        isoplane_execution::execution_engine::SettingsBindingError,
        isoplane_providers::application_secret_source::GuestSettings,
    };
    let rig = rig(isoplane_harness::fakes::execution_config("configuration"));
    let module = Revision::new("app", "v1");
    assert!(
        matches!(
            rig.cell
                .set_runtime_configuration("acme", &module, GuestSettings::default()),
            Err(SettingsBindingError::UnknownModule)
        ),
        "configuration must not create an unregistered module"
    );
    rig.cell
        .register_module(
            "acme",
            Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
            manifest("app"),
        )
        .expect("register module");
    assert!(
        matches!(
            rig.cell
                .set_runtime_configuration("another", &module, GuestSettings::default()),
            Err(SettingsBindingError::WrongTenant)
        ),
        "a tenant cannot configure another tenant's module"
    );
    assert!(
        rig.cell
            .set_runtime_configuration("acme", &module, GuestSettings::default())
            .is_ok(),
        "the registered owner can set its configuration"
    );
    rig.cell.shutdown();
}
