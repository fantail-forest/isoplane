use isoplane_harness::execution;
use std::sync::Arc;

use isoplane_contracts::identity::Revision;
use isoplane_harness::fakes::*;

use isoplane_harness::execution::manifest;

#[test]
fn runtime_configuration_requires_the_registered_module_owner() {
    use isoplane_contracts::{identity::CodeTier, lifecycle::LifecycleError};
    use isoplane_providers::application_secret_source::{SettingsError, SettingsSnapshot};
    let executor = execution::start(isoplane_harness::fakes::execution_config("configuration"));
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
        executor.register_with_grant(
            owner,
            Arc::new(FakeActivator::named(revision, FakeBehaviour::done())),
            manifest("app"),
            grant.clone(),
        )
    };
    assert!(
        executor.local_target(&module, CodeTier::Fast).is_err(),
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
        executor.local_target(&module, CodeTier::Fast).is_err(),
        "a failed binding cannot be used"
    );
    register("acme", module.clone()).expect("the owner may install the complete configuration");
    let published = executor.local_target(&module, CodeTier::Fast).unwrap();
    assert_eq!(
        bind_error("another", module.clone()),
        LifecycleError::Denied
    );
    assert_eq!(
        executor.local_target(&module, CodeTier::Fast).unwrap().id(),
        published.id()
    );
    executor.shutdown_blocking();
}
