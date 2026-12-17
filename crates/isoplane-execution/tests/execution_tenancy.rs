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
    use isoplane_contracts::{identity::CodeTier, lifecycle::LifecycleError};
    use isoplane_providers::application_secret_source::{SettingsError, SettingsSnapshot};
    let rig = rig(isoplane_harness::fakes::execution_config("configuration"));
    let module = Revision::new("app", "v1");
    let settings =
        SettingsSnapshot::freeze("acme", module.clone(), Default::default(), vec![]).unwrap();
    let grant = settings.authorize("acme", &module).unwrap();
    assert_eq!(grant.check("another", &module), Err(SettingsError::Denied));
    assert_eq!(
        grant.check("acme", &Revision::new("app", "v2")),
        Err(SettingsError::WrongEpoch)
    );
    let register = |owner, revision| {
        rig.cell.register_with_grant(
            owner,
            Arc::new(FakeActivator::named(revision, FakeBehaviour::done())),
            manifest("app"),
            grant.clone(),
        )
    };
    assert!(
        rig.cell.local_target(&module, CodeTier::Fast).is_err(),
        "configuration alone cannot create a registration"
    );
    let bind_error = |owner, revision| {
        register(owner, revision)
            .expect_err("mismatch")
            .downcast::<LifecycleError>()
            .unwrap()
    };
    assert_eq!(
        bind_error("another", module.clone()),
        LifecycleError::Denied,
        "a tenant cannot configure another tenant's module"
    );
    assert_eq!(
        bind_error("acme", Revision::new("app", "v2")),
        LifecycleError::Verification,
        "a grant is valid for just the pinned version"
    );
    assert!(
        rig.cell.local_target(&module, CodeTier::Fast).is_err(),
        "a failed binding cannot be used"
    );
    register("acme", module.clone()).expect("the owner may install the complete configuration");
    let published = rig.cell.local_target(&module, CodeTier::Fast).unwrap();
    assert_eq!(
        bind_error("another", module.clone()),
        LifecycleError::Denied
    );
    assert_eq!(
        rig.cell
            .local_target(&module, CodeTier::Fast)
            .unwrap()
            .registration,
        published.registration
    );
    rig.cell.shutdown_blocking();
}
