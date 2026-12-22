use super::*;
use crate::artifacts::ArtifactRetirements;
use crate::artifacts::{new_publication, ArtifactLease, RegistrationPins};

fn store() -> (tempfile::TempDir, DeploymentRecords) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let store = DeploymentRecords::open(root.path()).unwrap();
    (root, store)
}

#[test]
fn startup_releases_exclusion_even_while_a_child_inherits_the_file() {
    let (_root, records) = store();
    let startup = records.deployment().unwrap();
    // A child between fork and exec holds the same open file description.
    let inherited = startup.held.inherited();
    assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
    drop(startup);
    let next = records
        .deployment()
        .expect("the child must not prolong startup");
    drop(inherited);
    assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
    drop(next);
}

fn epoch(
    revision: isoplane_contracts::identity::Revision,
    values: &[u8],
) -> isoplane_contracts::identity::SettingsEpoch {
    use isoplane_contracts::identity::{GuestSettings, SettingsSnapshot};
    SettingsSnapshot::freeze(
        "owner",
        revision,
        GuestSettings::from_json(values).unwrap(),
        vec![],
    )
    .unwrap()
    .epoch()
}

fn publication(
    store: &DeploymentRecords,
    app: &str,
    version: &str,
) -> (DeploymentReceipt, ArtifactLease, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .prefix("artifact-")
        .tempdir_in(store.artifacts().path())
        .unwrap();
    let lease = ArtifactLease::create(directory.path()).unwrap();
    let path = directory.keep();
    let revision = isoplane_contracts::identity::Revision::new(app, version);
    let receipt = DeploymentReceipt::fixture(
        revision.clone(),
        &path,
        epoch(revision, b"{}"),
        "1.0.0",
        [0; 32],
        [0x11; 32],
    );
    (receipt, lease, path)
}

#[tokio::test]
async fn the_complete_inventory_is_pinned_in_configuration_order_or_nothing_is_held() {
    use isoplane_providers::application_metadata_source::LookupError;
    let (_root, records) = store();
    let (alpha, pin, path) = publication(&records, "alpha", "first");
    records.select_receipt("owner", &alpha, &pin).unwrap();
    drop(pin);

    let startup = |names: &[&str]| {
        crate::catalog::LocalApplicationCatalog::startup(
            &records,
            "owner",
            names,
            RegistrationPins::new(&records),
        )
    };
    assert!(startup(&[]).selected().await.unwrap().is_empty());
    let incomplete = startup(&["alpha", "beta"]);
    let failure = incomplete
        .selected()
        .await
        .err()
        .expect("missing beta must fail the complete read");
    assert_eq!(failure.reason(), LookupError::Unknown);
    assert!(
        matches!(failure,crate::catalog::SelectionError::Storage(RecordError::Missing(app)) if app=="beta")
    );
    assert!(ArtifactLease::try_acquire(&path).unwrap().is_some());

    let (beta, pin, _) = publication(&records, "beta", "second");
    let beta = beta.edited(|wire| {
        wire["runtimeProfile"] = serde_json::json!(
            isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                sdk_version: "2.0.1".into()
            }
        )
    });
    records.select_receipt("owner", &beta, &pin).unwrap();
    drop(pin);
    let complete = startup(&["beta", "alpha"]).selected().await.unwrap();
    assert_eq!(complete.len(), 2);
    for (loaded, (receipt, sdk)) in complete.iter().zip([(&beta, "2.0.1"), (&alpha, "1.0.0")]) {
        assert_eq!(loaded.template.revision, receipt.revision());
        assert_eq!(&loaded.policy, receipt.policy());
        assert_eq!(
            loaded.template.runtime.shared_runtime_sdk_version(),
            Some(sdk)
        );
        assert_eq!(loaded.template, receipt.template());
        records
            .verifier()
            .check(&loaded.proof, &loaded.template)
            .unwrap();
    }
    assert!(ArtifactLease::try_acquire(&path).unwrap().is_none());
    drop(complete);
    assert!(ArtifactLease::try_acquire(&path).unwrap().is_some());
    let foreign = crate::catalog::LocalApplicationCatalog::startup(
        &records,
        "other",
        &["alpha"],
        RegistrationPins::new(&records),
    );
    assert!(matches!(foreign.selected().await, Err(error) if error.reason()==LookupError::Denied));
}

#[test]
fn an_installation_can_only_complete_the_record_it_staged() {
    let (_root, records) = store();
    let (_other, other) = store();
    let producer = Arc::new(records.deployment().unwrap());
    let (receipt, _pin, _) = publication(&records, "app", "version");
    let mut condition = receipt.condition();
    condition.baseline = None;
    let descriptor = Descriptor {
        condition,
        owner: "owner".into(),
        policy: receipt.policy().clone(),
        template: None,
    };
    assert!(matches!(
        other.create(producer.clone(), descriptor.clone()),
        Err(MetadataError::Denied)
    ));
    let staged = records
        .create(producer.clone(), descriptor.clone())
        .unwrap();
    let second = records
        .create(producer.clone(), descriptor.clone())
        .unwrap();
    assert_eq!(second.descriptor(), staged.descriptor());
    let mut rival = descriptor.clone();
    rival.condition.settings = epoch(rival.condition.revision.clone(), br#"{"key":"changed"}"#);
    assert!(matches!(
        records.create(producer.clone(), rival),
        Err(MetadataError::Stale)
    ));
    let mut changed = receipt.condition();
    changed.bundle[0] ^= 1;
    assert!(matches!(staged.bind(&changed), Err(MetadataError::Stale)));
    assert!(matches!(
        staged.bind(&descriptor.condition),
        Err(MetadataError::Stale)
    ));
    let bound = staged.bind(&receipt.condition()).unwrap();
    let current = receipt.template();
    bound
        .commit_template(receipt.condition(), current.clone())
        .unwrap();
    let again = second.bind(&receipt.condition()).unwrap();
    assert_eq!(
        again.describe(&receipt.revision()).unwrap().template,
        Some(current)
    );
    let mut other_base = receipt.condition();
    other_base.baseline.as_mut().unwrap()[0] ^= 1;
    assert!(matches!(
        second.bind(&other_base),
        Err(MetadataError::Stale)
    ));
    drop(producer);
    assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
    drop((staged, second));
    drop(records.deployment().unwrap());
}

#[test]
fn offline_selection_requires_both_owners_and_the_exact_publication() {
    let (_root, records) = store();
    let (_other, foreign) = store();
    let exclusive = records.daemon().unwrap();
    let producer = Arc::new(records.deployment().unwrap());
    let (first, lease, _) = publication(&records, "app", "one");
    let reference = first.template();
    let pin = DeploymentPin::from_publication("owner", producer.proof(), first.clone(), lease);
    let other = foreign.daemon().unwrap();
    assert!(records
        .select(&exclusive, "owner", &pin, &reference)
        .is_err());
    let mut condition = first.condition();
    condition.baseline = None;
    let staged = records
        .create(
            producer.clone(),
            Descriptor {
                owner: "owner".into(),
                policy: first.policy().clone(),
                condition,
                template: None,
            },
        )
        .unwrap();
    let publication = staged.bind(&first.condition()).unwrap();
    assert!(records
        .select(&exclusive, "owner", &pin, &reference)
        .is_err());
    publication
        .commit_template(first.condition(), reference.clone())
        .unwrap();
    drop(staged);
    assert!(records.select(&other, "owner", &pin, &reference).is_err());
    assert!(records
        .select(&exclusive, "other", &pin, &reference)
        .is_err());
    assert!(records
        .select(&exclusive, "owner", &pin.readback(), &reference)
        .is_err());
    let mut changed = reference.clone();
    changed.settings.0[0] ^= 1;
    assert!(records.select(&exclusive, "owner", &pin, &changed).is_err());
    assert!(foreign.select(&other, "owner", &pin, &reference).is_err());
    assert!(!records.path("app").exists());
    records
        .select(&exclusive, "owner", &pin, &reference)
        .unwrap();
    records.confirm_receipt("owner", &first).unwrap();
    drop(producer);
    assert!(records
        .select(&exclusive, "owner", &pin, &reference)
        .is_err());
}

#[test]
fn pending_selection_owns_the_checked_bytes_until_a_single_commit() {
    let (_root, records) = store();
    let (one, lease, _) = publication(&records, "app", "one");
    drop(lease);
    let pin = RegistrationPins::new(&records)
        .candidate(one.clone())
        .unwrap();
    let mut intent = PublicationIntent {
        owner: "owner".into(),
        hosts: vec!["app.local".into()].into(),
        receipt: one.clone(),
    };
    let pending = records.prepare_selection(&intent, &pin).unwrap();
    drop(records.prepare_selection(&intent, &pin).unwrap());
    assert!(!records.path("app").exists());
    intent.receipt = intent
        .receipt
        .edited(|wire| wire["version"] = format!("{}x", intent.receipt.revision().version).into());
    assert!(matches!(
        records.prepare_selection(&intent, &pin),
        Err(RecordError::Identity(_))
    ));
    pending.commit().unwrap();
    records.confirm_receipt("owner", &one).unwrap();
    assert!(records.confirm_selection(&intent).is_err());
}

#[tokio::test]
async fn a_retired_version_can_be_selected_again_while_its_last_request_drains() {
    let (_root, records) = store();
    let (first, holder, _) = publication(&records, "app", "first");
    records.select_receipt("owner", &first, &holder).unwrap();
    drop(holder);

    let pins = RegistrationPins::new(&records);
    let startup =
        crate::catalog::LocalApplicationCatalog::startup(&records, "owner", &["app"], pins.clone());
    let draining = startup.selected().await.unwrap().remove(0).backing;
    let (second, holder, _) = publication(&records, "app", "second");
    records.select_receipt("owner", &second, &holder).unwrap();
    drop(holder);

    let intent = PublicationIntent {
        owner: "owner".into(),
        hosts: vec!["app.local".into()].into(),
        receipt: first,
    };
    let fresh = pins.candidate(intent.receipt.clone()).unwrap();
    assert!(records.prepare_selection(&intent, &draining).is_err());
    let pending = records.prepare_selection(&intent, &fresh).unwrap();
    records.confirm_receipt("owner", &second).unwrap();
    drop(draining);
    pending.commit().unwrap();
    records.confirm_selection(&intent).unwrap();
}

#[tokio::test]
async fn replacement_retains_only_the_selected_and_live_backing_artifacts() {
    let (_root, store) = store();
    let (old, producer, old_path) = publication(&store, "one", "first");
    store.select_receipt("owner", &old, &producer).unwrap();
    drop(producer);
    let running = store.load("owner", &["one"]).unwrap();
    let (second, producer, second_path) = publication(&store, "one", "second");
    store.select_receipt("owner", &second, &producer).unwrap();
    drop(producer);
    let (third, producer, third_path) = publication(&store, "one", "third");
    store.select_receipt("owner", &third, &producer).unwrap();
    drop(producer);
    store.collect().unwrap();
    assert!(
        old_path.is_dir(),
        "the active recovery pathname must remain available"
    );
    assert!(
        !second_path.exists(),
        "unused intermediate deployment is not history"
    );
    assert!(
        third_path.is_dir(),
        "selection survives without a running daemon"
    );
    let execution = running.into_iter().next().unwrap().backing;
    let retirements = ArtifactRetirements::default();
    execution.retain_for_execution(&retirements);
    // A worker returning the last reader must make progress while a
    // selection holds the installation transaction.
    let selection = store.transaction().unwrap();
    let (released, returned) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        drop(execution);
        released.send(()).unwrap();
    });
    let result = returned.recv_timeout(std::time::Duration::from_secs(5));
    drop(selection);
    worker.join().unwrap();
    result.expect("reader release waited for a selection");
    retirements.finish().await;
    assert!(!old_path.exists(), "retirement follows the last live owner");
    assert_eq!(
        store.load("owner", &["one"]).unwrap()[0]
            .backing
            .receipt()
            .revision()
            .version
            .as_str(),
        "third"
    );
}

#[test]
fn abandoned_preparation_cannot_replace_or_reclaim_another_apps_selection() {
    let (_root, store) = store();
    let (first, owner, first_path) = publication(&store, "one", "first");
    store.select_receipt("owner", &first, &owner).unwrap();
    drop(owner);
    let before = std::fs::read(store.path("one")).unwrap();
    let (_failed, producer, failed_path) = publication(&store, "two", "failed");
    store.collect().unwrap();
    assert!(
        failed_path.exists(),
        "a producer owns its unpublished output"
    );
    drop(producer);
    store.collect().unwrap();
    assert!(!failed_path.exists());
    assert!(first_path.exists());
    assert_eq!(std::fs::read(store.path("one")).unwrap(), before);
    assert!(matches!(
        store.load("owner", &["two"]),
        Err(RecordError::Missing(_))
    ));
}

#[test]
fn a_selection_without_preparation_inputs_requires_redeployment_and_keeps_its_backing() {
    let (_root, records) = store();
    let (first, producer, old) = publication(&records, "one", "first");
    records.select_receipt("owner", &first, &producer).unwrap();
    drop(producer);

    // An older selection has both digests but no preparation inputs.
    let path = records.path("one");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let (next, producer, _) = publication(&records, "one", "second");
    record["receipt"]["inputs"] = serde_json::Value::Null;
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(matches!(
        records.select_receipt("owner", &next, &producer),
        Err(RecordError::Record { .. })
    ));

    record["receipt"]
        .as_object_mut()
        .unwrap()
        .remove("inputs")
        .unwrap();
    assert!(serde_json::from_value::<DeploymentReceipt>(record["receipt"].clone()).is_err());
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(matches!(
        records.load("owner", &["one"]),
        Err(RecordError::Redeploy(_))
    ));
    records.collect().unwrap();
    assert!(old.is_dir());
    assert!(matches!(
        records.select_receipt("other", &next, &producer),
        Err(RecordError::Identity(_))
    ));
    records.select_receipt("owner", &next, &producer).unwrap();
    records.confirm_receipt("owner", &next).unwrap();
    records.collect().unwrap();
    assert!(!old.exists());
}

#[test]
fn corrupt_selection_refuses_both_replacement_and_garbage_collection() {
    let (_root, store) = store();
    let (first, producer, first_path) = publication(&store, "one", "first");
    store.select_receipt("owner", &first, &producer).unwrap();
    drop(producer);
    std::fs::write(store.path("one"), b"broken record").unwrap();
    let (next, producer, next_path) = publication(&store, "one", "next");
    assert!(matches!(
        store.select_receipt("owner", &next, &producer),
        Err(RecordError::Record { .. })
    ));
    drop(producer);
    assert!(matches!(store.collect(), Err(RecordError::Record { .. })));
    assert!(first_path.exists() && next_path.exists());
    assert_eq!(std::fs::read(store.path("one")).unwrap(), b"broken record");
}

#[test]
fn oversized_records_and_owner_changes_are_refused_without_replacement() {
    let (_root, store) = store();
    let (receipt, held_producer, _path) = publication(&store, "one", "first");
    store
        .select_receipt("owner", &receipt, &held_producer)
        .unwrap();
    let before = std::fs::read(store.path("one")).unwrap();
    assert!(matches!(
        store.select_receipt("other", &receipt, &held_producer),
        Err(RecordError::Identity(_))
    ));
    assert_eq!(std::fs::read(store.path("one")).unwrap(), before);
    let mut oversized = before;
    oversized.resize(1024 * 1024, b' ');
    oversized.push(b'x');
    std::fs::write(store.path("one"), oversized).unwrap();
    assert!(matches!(store.collect(), Err(RecordError::TooLarge(_))));
}

#[test]
fn oversized_replacements_preserve_readable_selections_and_collection() {
    fn sized(receipt: DeploymentReceipt, bytes: usize) -> DeploymentReceipt {
        let sized = |len| {
            receipt.edited(|wire| {
                wire["manifest"]["bindings"]["fetch_allowlist"] =
                    serde_json::json!(["x".repeat(len)])
            })
        };
        let overhead = serde_json::to_vec(&Selection {
            owner: "owner".into(),
            receipt: sized(0),
        })
        .unwrap()
        .len();
        sized(bytes - overhead)
    }

    let (_root, store) = store();
    let (first, producer, first_path) = publication(&store, "one", "first");
    let first = sized(first, 1024 * 1024);
    store.select_receipt("owner", &first, &producer).unwrap();
    drop(producer);
    let before = std::fs::read(store.path("one")).unwrap();
    assert_eq!(before.len(), 1024 * 1024);
    assert_eq!(
        store.load("owner", &["one"]).unwrap()[0]
            .backing
            .receipt()
            .revision()
            .version
            .as_str(),
        "first"
    );

    let (sibling, producer, sibling_path) = publication(&store, "two", "sibling");
    store.select_receipt("owner", &sibling, &producer).unwrap();
    drop(producer);
    let sibling_before = std::fs::read(store.path("two")).unwrap();
    let (next, producer, next_path) = publication(&store, "one", "next");
    let next = sized(next, 1024 * 1024 + 1);
    assert!(matches!(
        store.select_receipt("owner", &next, &producer),
        Err(RecordError::TooLarge(_))
    ));
    assert_eq!(std::fs::read(store.path("one")).unwrap(), before);
    assert_eq!(std::fs::read(store.path("two")).unwrap(), sibling_before);
    drop(producer);
    store.collect().unwrap();
    assert!(first_path.is_dir() && sibling_path.is_dir());
    assert!(!next_path.exists());
    assert_eq!(
        store.load("owner", &["one"]).unwrap()[0]
            .backing
            .receipt()
            .revision()
            .version
            .as_str(),
        "first"
    );
}

#[test]
fn configured_app_retirement_preserves_current_apps_and_live_old_files() {
    let (_root, store) = store();
    let (first, producer, path) = publication(&store, "one", "first");
    store.select_receipt("owner", &first, &producer).unwrap();
    drop(producer);
    let running = store.load("owner", &["one"]).unwrap();
    let (routes, _) = crate::catalog::RoutePublication::installed(store.clone(), "owner", 2);
    let mut guard = routes.begin_startup().unwrap();
    routes
        .restoration()
        .finish_startup(&mut guard, &[])
        .unwrap();
    drop(guard);
    store.collect().unwrap();
    assert!(path.exists());
    assert!(matches!(
        store.load("owner", &["one"]),
        Err(RecordError::Missing(_))
    ));
    drop(running);
    store.collect().unwrap();
    assert!(!path.exists());
}
#[test]
fn collection_reclaims_a_crash_before_marker_creation_but_never_an_allocated_owner() {
    let (_root, store) = store();
    let abandoned = store.artifacts().path().join("artifact-crashed");
    {
        let _transaction = store.transaction().unwrap();
        protected::directory(&abandoned).unwrap();
    }
    let (active, owner, _) = new_publication(&store.deployment().unwrap()).unwrap();
    store.collect().unwrap();
    assert!(!abandoned.exists());
    assert!(active.path().is_dir());
    let path = active.keep();
    drop(owner);
    store.collect().unwrap();
    assert!(!path.exists());
}
#[test]
fn durable_selection_is_bound_to_the_full_receipt_and_issuing_installation() {
    use isoplane_contracts::lifecycle::LifecycleError;
    let (root, records) = store();
    let (receipt, producer, _) = publication(&records, "app", "v1");
    records
        .select_receipt("owner", &receipt, &producer)
        .unwrap();
    drop(producer);
    let candidate = RegistrationPins::new(&records)
        .candidate(receipt.clone())
        .unwrap();
    assert!(candidate.selection(&records, &receipt).unwrap().verify());
    drop(candidate);
    let selected = records.load("owner", &["app"]).unwrap();
    assert!(matches!(
        selected[0].backing.selection(&records, &receipt),
        Err(RecordError::Identity(_))
    ));
    let proof = selected[0].proof.clone();
    let image = receipt.template();
    let verifier = records.verifier();
    verifier.check(&proof, &image).unwrap();
    let unrelated = DeploymentRecords::open(root.path()).unwrap();
    assert_eq!(
        unrelated.verifier().check(&proof, &image),
        Err(LifecycleError::Denied)
    );
    let other = receipt.edited(|wire| wire["settingsDigest"] = hex::encode([0xaf; 32]).into());
    assert_eq!(
        verifier.check(&proof, &other.template()),
        Err(LifecycleError::Stale)
    );
    records.confirm_receipt("owner", &receipt).unwrap();
    assert!(matches!(
        records.confirm_receipt("owner", &other),
        Err(RecordError::Identity(_))
    ));
    let changed = receipt
        .edited(|wire| wire["manifest"]["bindings"]["fetch_allowlist"] = serde_json::json!([]));
    assert!(matches!(
        records.confirm_receipt("owner", &changed),
        Err(RecordError::Identity(_))
    ));

    std::fs::remove_file(records.path("app")).unwrap();
    let retry = records.confirm_receipt("owner", &receipt);
    assert!(
        matches!(&retry, Err(RecordError::Missing(app)) if app == "app"),
        "confirming a selection that has disappeared returned {retry:?}"
    );
}

#[test]
fn startup_excludes_producers_until_readiness_even_for_an_empty_inventory() {
    use crate::catalog::{PublicationError, RoutePublication};
    let (_root, records) = store();
    let (receipt, pin, _) = publication(&records, "old", "v1");
    records.select_receipt("owner", &receipt, &pin).unwrap();
    drop(pin);
    let (routes, _) = RoutePublication::installed(records.clone(), "owner", 5);
    let (peer, _) = RoutePublication::installed(records.clone(), "owner", 5);
    let producer = records.deployment().unwrap();
    assert!(matches!(
        routes.begin_startup(),
        Err(PublicationError::Unavailable)
    ));
    drop(producer);
    let mut guard = routes.begin_startup().unwrap();
    assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
    assert!(matches!(
        peer.begin_startup(),
        Err(PublicationError::Unavailable)
    ));
    assert_eq!(
        routes
            .restoration()
            .finish_startup(&mut guard, &["unregistered"]),
        Err(PublicationError::Stale)
    );
    records
        .confirm_receipt("owner", &receipt)
        .expect("a failed set must not remove omitted applications");
    routes
        .restoration()
        .finish_startup(&mut guard, &[])
        .unwrap();
    assert!(matches!(
        records.load("owner", &["old"]),
        Err(RecordError::Missing(_))
    ));
    assert!(
        matches!(records.deployment(), Err(RecordError::Busy(_))),
        "the guard still owns startup until listeners are ready"
    );
    drop(guard);
    drop(records.deployment().unwrap());
    assert!(matches!(
        routes.begin_startup(),
        Err(PublicationError::Unavailable)
    ));
}

#[test]
fn a_guard_is_bound_to_the_routes_that_acquired_it() {
    use crate::catalog::{PublicationError, RoutePublication};
    let (_root, records) = store();
    let (_other, foreign) = store();
    let (routes, _) = RoutePublication::installed(records.clone(), "owner", 1);
    let (peer, _) = RoutePublication::installed(foreign, "owner", 1);
    let mut guard = routes.begin_startup().unwrap();
    let _peer_guard = peer.begin_startup().unwrap();
    assert_eq!(
        peer.restoration().finish_startup(&mut guard, &[]),
        Err(PublicationError::Denied)
    );
    drop(guard);
    let mut fresh = routes.begin_startup().unwrap();
    routes
        .restoration()
        .finish_startup(&mut fresh, &[])
        .unwrap();
}

#[tokio::test]
async fn retirement_checks_all_selections_and_defers_until_the_next_clean_pass() {
    let (_root, store) = store();
    let (old, producer, old_path) = publication(&store, "one", "first");
    store.select_receipt("owner", &old, &producer).unwrap();
    drop(producer);
    let reader = store.load("owner", &["one"]).unwrap().remove(0).backing;
    let retirements = ArtifactRetirements::default();
    reader.retain_for_execution(&retirements);
    let (new, held_producer, _) = publication(&store, "one", "next");
    store.select_receipt("owner", &new, &held_producer).unwrap();
    let unrelated = store.path("two");
    protected::write_new(&unrelated, b"{").unwrap();
    drop(reader);
    retirements.finish().await;
    assert!(
        old_path.is_dir(),
        "a failed installation scan must retain retired artifacts"
    );
    std::fs::remove_file(unrelated).unwrap();
    store.collect().unwrap();
    assert!(!old_path.exists());
}

#[test]
fn acquisition_rejects_replaced_directories_before_touching_the_replacements() {
    for name in ["selected", "registry", ""] {
        let (root, records) = store();
        let path = root.path().join(name);
        let host = tempfile::tempdir().unwrap();
        let original = host.path().join("moved");
        std::fs::rename(&path, &original).unwrap();
        protected::directory(&path).unwrap();
        let acquired = records.deployment().is_ok();
        let touched = std::fs::read_dir(&path).unwrap().next().is_some();
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::rename(&original, &path).unwrap();
        assert!(
            !acquired && !touched,
            "replacement {name:?} must invalidate the authority"
        );
    }
}

#[test]
fn lock_markers_must_be_single_link_private_regular_files() {
    let (root, records) = store();
    let path = root.path().join("deploy.lock");
    protected::write_new(&path, b"").unwrap();
    std::fs::hard_link(&path, root.path().join("shared")).unwrap();
    assert!(records.deployment().is_err());
    let (_receipt, claim, directory) = publication(&records, "one", "first");
    drop(claim);
    std::fs::hard_link(directory.join("owner.lock"), root.path().join("mirror")).unwrap();
    assert!(ArtifactLease::try_acquire(&directory).is_err());
}

#[test]
fn pinning_cannot_follow_a_substituted_application_directory() {
    let (root, records) = store();
    let (receipt, producer, path) = publication(&records, "one", "first");
    records
        .select_receipt("owner", &receipt, &producer)
        .unwrap();
    drop(producer);
    let foreign = root.path().join("outside");
    std::fs::rename(&path, &foreign).unwrap();
    std::os::unix::fs::symlink(&foreign, &path).unwrap();
    assert!(records.load("owner", &["one"]).is_err());
    let _ = records.collect();
    assert!(foreign.join("owner.lock").is_file());
}

#[test]
fn a_valid_json_record_with_a_broken_digest_blocks_reclamation() {
    let (_root, records) = store();
    let (selected, held_owner, _) = publication(&records, "one", "first");
    records
        .select_receipt("owner", &selected, &held_owner)
        .unwrap();
    let mut modified = serde_json::to_value(Selection {
        owner: "owner".into(),
        receipt: selected,
    })
    .unwrap();
    *modified
        .get_mut("receipt")
        .unwrap()
        .get_mut("manifestSha256")
        .unwrap() = "x".into();
    std::fs::write(records.path("one"), serde_json::to_vec(&modified).unwrap()).unwrap();
    let (_, producer, path) = publication(&records, "two", "outdated");
    drop(producer);
    assert!(records.collect().is_err());
    assert!(path.is_dir());
}

#[test]
fn a_changed_lease_blocks_a_pending_commit() {
    let (root, records) = store();
    let (receipt, producer, path) = publication(&records, "app", "first");
    drop(producer);
    let pin = RegistrationPins::new(&records)
        .candidate(receipt.clone())
        .unwrap();
    let intent = PublicationIntent {
        owner: "owner".into(),
        hosts: vec!["app.local".into()].into(),
        receipt,
    };
    let pending = records.prepare_selection(&intent, &pin).unwrap();
    std::fs::rename(path.join("owner.lock"), root.path().join("moved")).unwrap();
    protected::write_new(&path.join("owner.lock"), b"").unwrap();
    assert!(pending.commit().is_err());
    assert!(!records.path("app").exists());
}

#[test]
fn cleanup_distinguishes_a_reader_a_broken_marker_and_a_removable_orphan() {
    let (root, records) = store();
    let (_active, reader, path) = publication(&records, "one", "live");
    let (_broken, unowned, broken) = publication(&records, "two", "stale");
    drop(unowned);
    std::fs::hard_link(broken.join("owner.lock"), root.path().join("shared")).unwrap();
    let (_orphan, old, retired) = publication(&records, "three", "abandoned");
    drop(old);
    let report = records.collect().unwrap();
    assert_eq!((report.removed, report.deferred, report.failed), (1, 1, 1));
    assert!(!retired.exists());
    assert!(path.exists() && broken.exists());
    drop(reader);
    std::fs::remove_file(root.path().join("shared")).unwrap();
    let report = records.collect().unwrap();
    assert_eq!((report.removed, report.deferred, report.failed), (2, 0, 0));
    assert!(!path.exists() && !broken.exists());
}

#[test]
fn a_later_claim_of_the_same_artifact_does_not_revive_an_abandoned_decision() {
    let (_root, records) = store();
    let (receipt, producer, _) = publication(&records, "app", "first");
    drop(producer);
    let pins = RegistrationPins::new(&records);
    let initial = pins.candidate(receipt.clone()).unwrap();
    let intent = PublicationIntent {
        owner: "owner".into(),
        hosts: vec!["app.local".into()].into(),
        receipt,
    };
    let abandoned = records.prepare_selection(&intent, &initial).unwrap();
    drop(initial);
    let later = pins.candidate(intent.receipt.clone()).unwrap();
    assert!(abandoned.commit().is_err());
    assert!(!records.path("app").exists());
    records
        .prepare_selection(&intent, &later)
        .unwrap()
        .commit()
        .unwrap();
    records.confirm_selection(&intent).unwrap();
}
