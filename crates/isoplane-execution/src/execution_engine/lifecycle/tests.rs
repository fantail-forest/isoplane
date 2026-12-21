use super::*;
use std::time::Duration;

use crate::{
    execution_engine::{
        admission::fixtures::RequestRoute,
        fixtures::{executor, http, manifest},
        instances::fixtures::{Allocation, LifecycleTier},
        ExecutionConfig, ExecutionEngine,
    },
    fakes::{FakeActivator, FakeBehaviour},
};

#[test]
fn an_instance_keeps_its_versions_settings_after_retirement() {
    use isoplane_providers::application_secret_source::GuestSettings;
    use isoplane_sandbox::wasm_sandbox::testing::{GuestImport, PlatformServices};
    let executor = executor(crate::fakes::execution_config("settings"));
    let activate = |version: &str, settings: &[u8]| {
        let module = Revision::new("app", version);
        let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            "owner",
            module.clone(),
            GuestSettings::from_json(settings).unwrap(),
            vec![],
        )
        .unwrap()
        .authorize("owner", &module)
        .unwrap();
        executor
            .register_with_grant(
                "owner",
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                manifest("app"),
                grant,
            )
            .unwrap();
        let entry = executor.lifecycle.current(&module).unwrap();
        executor.instances.reuse_or_restore(&entry, None).unwrap().0
    };
    let first = br#"{"key":"first"}"#;
    let second = br#"{"key":"second"}"#;
    let old = activate("v1", first);
    let new = activate("v2", second);
    executor.retire_module(&Revision::new("app", "v1"));
    for (slot, expected) in [(old, first.as_slice()), (new, second.as_slice())] {
        let mut actual = [0; 64];
        let size = slot
            .test_context()
            .bindings()
            .call_fill(
                GuestImport {
                    import: isoplane_contracts::guest::imports::HostImport::RuntimeConfigGet,
                    payload: &[],
                    scalars: [0; 3],
                },
                &mut actual,
            )
            .unwrap();
        assert_eq!(size, expected.len() as i64);
        assert_eq!(&actual[..expected.len()], expected);
    }
    executor.shutdown_blocking();
}

#[test]
fn replacing_a_registered_module_discards_its_previous_idle_guests() {
    let executor = ExecutionEngine::build(
        ExecutionConfig {
            exec_threads: 1,
            ..crate::fakes::execution_config("replacement")
        },
        crate::execution_engine::fixtures::services(),
    )
    .expect("executor without workers");
    let register = |tenant: &str, app: &str| {
        executor.register_module(
            tenant,
            Arc::new(FakeActivator::named(
                Revision::new(app, "v1"),
                FakeBehaviour::done(),
            )),
            manifest(app),
        )
    };
    let module = Revision::new("replaced", "v1");
    register("first", "replaced").expect("first registration");
    let response = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
        )
        .expect("request");
    assert_eq!(
        executor.scheduler.queued_count(),
        1,
        "one request is queued"
    );
    executor.scheduler.run_queued_dispatch();
    let slot = executor
        .slot(response.try_recv().expect("response").instance)
        .expect("idle guest");
    assert_eq!(slot.state(), LifecycleTier::Parked);
    register("first", "replaced").expect("replacement registration");
    assert_eq!(
        slot.state(),
        LifecycleTier::Discarded,
        "replacement retires the old pool"
    );
    assert!(
        executor.slot(slot.id()).is_none(),
        "a retired generation cannot retain a discarded resident"
    );
    register("second", "second").expect("discarded guests release capacity");
    executor.shutdown_blocking();
}

#[test]
fn application_admission_counts_versions_and_releases_discarded_instances() {
    let executor = executor(ExecutionConfig {
        instances_per_application: 2,
        ..crate::fakes::execution_config("app-cap")
    });
    let register = |tenant: &str, app: &str, version: &str| {
        let module = Revision::new(app, version);
        let manifest = manifest(app);
        executor
            .register_module(
                tenant,
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                manifest,
            )
            .expect("register application");
        executor.lifecycle.current(&module).unwrap()
    };
    let old = register("tenant", "app", "v1");
    let (first, _) = executor
        .instances
        .reuse_or_restore(&old, None)
        .expect("first activation");
    let (second, _) = executor
        .instances
        .reuse_or_restore(&old, None)
        .expect("second activation");
    let new = register("second-deployer", "app", "v2");
    let failure = executor
        .instances
        .reuse_or_restore(&new, None)
        .err()
        .expect("another version's instances count");
    assert!(matches!(
        failure,
        crate::execution_engine::state::PlacementError::Busy
    ));
    let independent = register("other-tenant", "other-app", "v1");
    assert!(executor
        .instances
        .reuse_or_restore(&independent, None)
        .is_ok());
    let retained_context = first.test_context().clone();
    executor
        .scheduler
        .completion()
        .evict_instance(&executor.instances.settlement(&first.lock_execution()));
    drop(first);
    let (replacement, _) = executor
        .instances
        .reuse_or_restore(&new, None)
        .expect("discard frees capacity");
    assert_ne!(
        replacement.id(),
        retained_context.test_platform().instance()
    );
    assert!(matches!(
        executor.instances.return_fixture(&new, &replacement),
        crate::execution_engine::instances::Release::Pooled
    ));
    let (reused, source) = executor
        .instances
        .reuse_or_restore(&new, None)
        .expect("warm reuse needs no reservation");
    assert_eq!(source, Allocation::Reused);
    assert_eq!(reused.id(), replacement.id());
    assert!(executor.instances.reuse_or_restore(&new, None).is_err());
    executor
        .scheduler
        .completion()
        .evict_instance(&executor.instances.settlement(&second.lock_execution()));
    drop(second);
    assert!(executor.instances.reuse_or_restore(&new, None).is_ok());
    executor.shutdown_blocking();
}

#[test]
fn a_live_version_can_replace_an_idle_sibling_at_the_application_cap() {
    let executor = executor(ExecutionConfig {
        instances_per_application: 1,
        ..crate::fakes::execution_config("split-cap")
    });
    let register = |version| {
        let module = Revision::new("app", version);
        let limits = manifest("app");
        executor
            .register_module(
                "tenant",
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                limits,
            )
            .expect("register live version");
        executor.lifecycle.current(&module).unwrap()
    };
    let old = register("v1");
    let new = register("v2");
    let (first, _) = executor
        .instances
        .reuse_or_restore(&old, None)
        .expect("first activation");
    assert!(
        executor.instances.reuse_or_restore(&new, None).is_err(),
        "an acquired slot is not idle"
    );
    assert!(matches!(
        executor.instances.return_fixture(&old, &first),
        crate::execution_engine::instances::Release::Pooled
    ));
    let (second, _) = executor
        .instances
        .reuse_or_restore(&new, None)
        .expect("replace idle sibling");
    assert_ne!(first.id(), second.id());
    assert_eq!(first.state(), LifecycleTier::Discarded);
    assert!(
        executor.instances.reuse_or_restore(&old, None).is_err(),
        "the cap still applies"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_request_at_the_application_instance_cap_receives_service_unavailable() {
    let executor = executor(ExecutionConfig {
        instances_per_application: 0,
        ..crate::fakes::execution_config("app-refusal")
    });
    let module = Revision::new("app", "v1");
    let manifest = manifest("app");
    executor
        .register_module(
            "tenant",
            Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
            manifest,
        )
        .expect("register denied application");
    let response = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
            Duration::from_secs(10),
        )
        .expect("bounded admission response");
    assert_eq!(response.status, 503);
    assert_eq!(response.body.as_ref(), b"instance_capacity_unavailable");
    assert!(executor.resident_ids().is_empty());
    executor.shutdown_blocking();
}
#[test]
fn only_the_current_reuse_hold_can_resume_the_predecessor() {
    use isoplane_contracts::identity::RegistrationAuthority;
    use isoplane_contracts::lifecycle::SelectionDecision;
    let engine = executor(crate::fakes::execution_config("reuse"));
    let revision = Revision::new("one", "v1");
    let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
        "owner",
        revision.clone(),
        Default::default(),
        vec![],
    )
    .unwrap()
    .authorize("owner", &revision)
    .unwrap();
    let registration = engine
        .register_generation(
            "owner",
            Arc::new(FakeActivator::named(
                revision.clone(),
                FakeBehaviour::done(),
            )),
            manifest("one"),
            grant,
            false,
        )
        .unwrap();
    let entry = engine.lifecycle.current(&revision).unwrap();
    let release = || {
        let (slot, _) = engine.instances.reuse_or_restore(&entry, None).unwrap();
        engine.instances.return_fixture(&entry, &slot);
        entry.generation().idle()
    };
    let successor = || {
        RegistrationAuthority::issue(entry.tenant().to_owned(), revision.clone())
            .unwrap()
            .id()
    };
    assert_eq!(release(), 1);
    let candidate = successor();
    let first = registration.hold_reuse(candidate).unwrap();
    assert_eq!(entry.generation().idle(), 0);
    let second = registration.hold_reuse(successor()).unwrap();
    // Restaging the first candidate does not reinstate its original hold.
    let retry = registration.hold_reuse(candidate).unwrap();
    drop(second);
    assert_eq!(release(), 0, "stale hold released a later hold");
    drop(first);
    assert_eq!(release(), 0, "earlier staging released the retry");
    retry.resolve(SelectionDecision::Rejected);
    assert_eq!(release(), 1, "rollback left the predecessor retired");
    let third = registration.hold_reuse(successor()).unwrap();
    registration.retire();
    drop(third);
    assert_eq!(release(), 0, "drain is irreversible");
    engine.shutdown_blocking();
}
