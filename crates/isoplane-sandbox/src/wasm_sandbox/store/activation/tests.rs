use super::*;
use crate::wasm_sandbox::{
    image::format::{PreparedIdentity, PreparedTemplate},
    platform::InstancePlatform,
    Completion, PlatformServices, RemainingBudget, RestoredImage, SandboxProfile,
};
use isoplane_contracts::{
    identity::{CodeTier, DispatchId, InstanceId, Revision, RuntimeVersion},
    lifecycle::{TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_secret_source::SettingsSnapshot,
    artifact_manager::{ArtifactError, TemplateLease},
};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::wasm_sandbox::store::inspection::Quiet;

struct Resources {
    platform: InstancePlatform,
    bindings: AtomicUsize,
    releases: AtomicUsize,
}

impl StoreResources for Resources {
    fn instance(&self) -> InstanceId {
        self.platform.instance()
    }
    fn belongs_to(&self, lease: &Arc<ExecutableLease>) -> bool {
        self.platform.belongs_to(lease)
    }
    fn bindings(self: Arc<Self>) -> Box<dyn PlatformServices> {
        self.bindings.fetch_add(1, Ordering::Relaxed);
        Box::new(Quiet)
    }
    fn has_trap(&self) -> bool {
        false
    }
    fn release(&self) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }
}

struct Charge(Arc<AtomicUsize>);
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn request(lease: &Arc<ExecutableLease>) -> (StoreRequest, Arc<Resources>, Arc<AtomicUsize>) {
    let id = InstanceId::issue().unwrap();
    let resources = Arc::new(Resources {
        platform: InstancePlatform::for_lease(id, Default::default(), lease).unwrap(),
        bindings: Default::default(),
        releases: Default::default(),
    });
    let charges = Arc::new(AtomicUsize::new(0));
    let request = StoreRequest::reserve(id, resources.clone(), Charge(charges.clone()));
    (request, resources, charges)
}

fn engine() -> Arc<WasmSandbox> {
    Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 1,
            pooling: true,
            max_memory_bytes: 4 << 20,
            guard_size_bytes: 2 << 20,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn revision() -> Revision {
    Revision::new("app", "one")
}

fn product(engine: &WasmSandbox) -> PreparedTemplate {
    let bytes = wat::parse_str(
        r#"(module
        (memory (export "memory") 2)
        (func (export "isoplane_initialize") (result i64)
            i32.const 22 i32.const 42 i32.store8 i64.const 0)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 2048)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0))"#,
    )
    .unwrap();
    let source = engine.load_layer_source(&bytes).unwrap();
    let mut guest = engine.open_fixture(&source, Box::new(Quiet)).unwrap();
    assert_eq!(
        guest.run_initialize(RemainingBudget::default()).completion,
        Completion::Done
    );
    engine
        .prepare_initialized_template(
            &source,
            &mut guest,
            PreparedIdentity {
                input_hash: *blake3::hash(&bytes).as_bytes(),
                runtime_profile: RuntimeVersion::RawWasm.digest().unwrap(),
                initialization_hash: [2; 32],
            },
            Default::default(),
        )
        .unwrap()
}

fn load(engine: &WasmSandbox, product: &PreparedTemplate) -> RestoredImage {
    let directory = tempfile::tempdir().unwrap();
    engine
        .restore_capture(product, None, directory.path())
        .unwrap()
}

fn input(product: &PreparedTemplate, image: RestoredImage) -> TemplateLease<RestoredImage> {
    let settings =
        SettingsSnapshot::freeze("owner", revision(), Default::default(), vec![]).unwrap();
    TemplateLease {
        owner: "owner".into(),
        reference: TemplateReference {
            revision: revision(),
            runtime: RuntimeVersion::RawWasm,
            manifest_sha256: product.manifest_sha256().unwrap(),
            settings: settings.epoch().session_digest(),
            scope: TemplateScope::Session,
        },
        image,
        grant: settings.authorize("owner", &revision()).unwrap(),
        policy: serde_json::from_value(
            serde_json::json!({"name":"app","guest_memory_bytes":262144}),
        )
        .unwrap(),
        tier: CodeTier::Fast,
    }
}

fn serving(engine: &Arc<WasmSandbox>, product: &PreparedTemplate) -> Arc<ExecutableLease> {
    Arc::new(
        ServingTemplate::prepared(input(product, load(engine, product)), engine.clone(), None)
            .unwrap(),
    )
}

#[test]
fn a_digest_or_runtime_cannot_be_substituted_when_issuing_a_serving_lease() {
    let engine = engine();
    let product = product(&engine);
    let descriptor = || input(&product, load(&engine, &product));
    let mut changed = descriptor();
    changed.reference.manifest_sha256[1] ^= 1;
    assert!(matches!(
        ServingTemplate::prepared(changed, engine.clone(), None),
        Err(ArtifactError::Corrupt)
    ));
    let mut changed = descriptor();
    changed.reference.runtime = RuntimeVersion::SharedRuntime {
        sdk_version: "other".into(),
    };
    assert!(matches!(
        ServingTemplate::prepared(changed, engine.clone(), None),
        Err(ArtifactError::Incompatible)
    ));
}

#[test]
fn an_activated_store_owns_one_charge_until_revocation_and_a_capacity_miss_can_retry() {
    let engine = engine();
    let product = product(&engine);
    let lease = serving(&engine, &product);
    let (mut first, scope, charged) = request(&lease);
    let live = WasmSandbox::activate(&lease, &mut first, None).unwrap();
    assert!(matches!(
        WasmSandbox::activate(&lease, &mut first, None),
        Err(ActivationError::Corrupt(_))
    ));
    drop(first);
    assert_eq!(charged.load(Ordering::Relaxed), 0);
    assert_eq!(scope.releases.load(Ordering::Relaxed), 0);
    let (mut next, scope2, charged2) = request(&lease);
    assert!(matches!(
        WasmSandbox::activate(&lease, &mut next, None),
        Err(ActivationError::Capacity)
    ));
    assert_eq!(charged2.load(Ordering::Relaxed), 0);
    assert_eq!(scope2.releases.load(Ordering::Relaxed), 0);
    live.discard();
    drop(live);
    assert_eq!(charged.load(Ordering::Relaxed), 1);
    assert_eq!(scope.releases.load(Ordering::Relaxed), 1);
    let restored = WasmSandbox::activate(&lease, &mut next, None).unwrap();
    drop(next);
    drop(lease);
    assert_eq!(
        restored.memory_len(),
        2 * isoplane_contracts::guest::WASM_PAGE_SIZE
    );
    drop(restored);
    assert_eq!(charged2.load(Ordering::Relaxed), 1);
    assert_eq!(scope2.releases.load(Ordering::Relaxed), 1);
}

#[test]
fn resources_cannot_be_moved_between_identical_publications_or_instance_ids() {
    let engine = engine();
    let product = product(&engine);
    let lease = serving(&engine, &product);
    let other = serving(&engine, &product);
    let (mut fresh, scope, charged) = request(&lease);
    assert!(matches!(
        WasmSandbox::activate(&other, &mut fresh, None),
        Err(ActivationError::Corrupt(_))
    ));
    drop(fresh);
    assert_eq!(charged.load(Ordering::Relaxed), 1);
    assert_eq!(scope.releases.load(Ordering::Relaxed), 1);
    assert_eq!(scope.bindings.load(Ordering::Relaxed), 0);
    let (mut forged, scope, _) = request(&lease);
    forged.instance = InstanceId::issue().unwrap();
    assert!(matches!(
        WasmSandbox::activate(&lease, &mut forged, None),
        Err(ActivationError::Corrupt(_))
    ));
    assert_eq!(scope.bindings.load(Ordering::Relaxed), 0);
}

#[test]
fn a_transient_grant_read_can_recover_before_entering_the_guest() {
    let engine = engine();
    let product = product(&engine);
    let unavailable = std::sync::atomic::AtomicBool::new(true);
    let source = crate::wasm_sandbox::ImageSource {
        revalidate: Box::new(move || {
            if unavailable.swap(false, Ordering::Relaxed) {
                Err(ArtifactError::Unavailable)
            } else {
                Ok(())
            }
        }),
        reload: Box::new(|| panic!("healthy image must stay mapped")),
    };
    let lease = Arc::new(
        ServingTemplate::prepared(
            input(&product, load(&engine, &product)),
            engine,
            Some(source),
        )
        .unwrap(),
    );
    let (mut reservation, resources, _) = request(&lease);
    let live = WasmSandbox::activate(&lease, &mut reservation, None).unwrap();
    assert_eq!(
        live.memory_len(),
        2 * isoplane_contracts::guest::WASM_PAGE_SIZE
    );
    assert_eq!(resources.bindings.load(Ordering::Relaxed), 1);
}

#[test]
fn restore_rechecks_the_original_policy_and_rejects_the_wrong_engine_or_an_oversize_image() {
    let sandbox = engine();
    let product = product(&sandbox);
    let descriptor = || input(&product, load(&sandbox, &product));
    let mut changed = ServingTemplate::prepared(descriptor(), sandbox.clone(), None).unwrap();
    changed.policy.bindings.fetch_allowlist = Some(vec![].into());
    let mut small = descriptor();
    small.policy.guest_memory_bytes = Some(
        isoplane_contracts::config::GuestMemoryBytes::new(
            isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
        )
        .unwrap(),
    );
    let refusal = |lease| {
        let lease = Arc::new(lease);
        let (mut fresh, scope, charged) = request(&lease);
        let error = WasmSandbox::activate(&lease, &mut fresh, None)
            .err()
            .unwrap();
        drop(fresh);
        assert_eq!(scope.bindings.load(Ordering::Relaxed), 0);
        assert_eq!(scope.releases.load(Ordering::Relaxed), 1);
        assert_eq!(charged.load(Ordering::Relaxed), 1);
        error
    };
    assert!(matches!(refusal(changed), ActivationError::Corrupt(_)));
    assert!(matches!(
        refusal(ServingTemplate::prepared(descriptor(), engine(), None).unwrap()),
        ActivationError::Incompatible
    ));
    assert!(matches!(
        refusal(ServingTemplate::prepared(small, sandbox.clone(), None).unwrap()),
        ActivationError::MemoryLimit
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn a_prefetched_mapping_can_only_serve_its_issuing_publication() {
    let engine = engine();
    let product = product(&engine);
    let lease = serving(&engine, &product);
    let other = serving(&engine, &product);
    let mapping = ServingTemplate::prefetch(&lease).unwrap().unwrap();
    let (mut next, _, _) = request(&other);
    assert!(matches!(
        WasmSandbox::activate(&other, &mut next, Some(mapping)),
        Err(ActivationError::Corrupt(_))
    ));
    let owned = ServingTemplate::prefetch(&other).unwrap().unwrap();
    let (mut fresh, _, _) = request(&other);
    let live = WasmSandbox::activate(&other, &mut fresh, Some(owned)).unwrap();
    assert_eq!(
        live.memory_len(),
        2 * isoplane_contracts::guest::WASM_PAGE_SIZE
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_quarantined_mapping_cannot_be_rebound_or_replaced_by_identical_bytes_from_another_engine() {
    let sandbox = engine();
    let product = product(&sandbox);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publication");
    product.publish(&path).unwrap();
    let recovered = load(&sandbox, &product);
    let foreign = load(&engine(), &product);
    let identity = recovered.prepared_identity();
    // SAFETY: this sandbox compiled the fixture into a private directory.
    // Only whole baseline pages are lost under the Linux read watch below.
    let original = unsafe {
        sandbox.restore_image(
            &path,
            crate::wasm_sandbox::ImageSelection::Inputs {
                identity,
                base: None,
            },
            &[],
        )
    }
    .unwrap();
    let backing = original.fixture().memory_image_arc();
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = attempts.clone();
    let reload = crate::wasm_sandbox::ImageSource {
        revalidate: Box::new(|| Ok(())),
        reload: Box::new(move || {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(foreign.clone())
            } else {
                Ok(recovered.clone())
            }
        }),
    };
    let lease = Arc::new(
        ServingTemplate::prepared(input(&product, original), sandbox.clone(), Some(reload))
            .unwrap(),
    );
    let mapping = ServingTemplate::prefetch(&lease).unwrap().unwrap();
    isoplane_test_support::mapped_backing::truncate(&path.join("baseline.bin"));
    backing.page_eq(0, &[0; crate::wasm_sandbox::image::IMAGE_PAGE_BYTES]);
    assert!(backing.storage_failed());
    let (mut retained, _, _) = request(&lease);
    assert!(matches!(
        WasmSandbox::activate(&lease, &mut retained, Some(mapping)),
        Err(ActivationError::StorageFault(_))
    ));
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
    let (mut wrong, _, _) = request(&lease);
    assert!(matches!(
        WasmSandbox::activate(&lease, &mut wrong, None),
        Err(ActivationError::Incompatible)
    ));
    let (mut fresh, _, _) = request(&lease);
    let live = WasmSandbox::activate(&lease, &mut fresh, None).unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    assert_eq!(
        live.memory_len(),
        2 * isoplane_contracts::guest::WASM_PAGE_SIZE
    );
}

#[test]
fn a_slice_claim_checks_discard_and_exclusivity_before_reading_its_clock() {
    use crate::wasm_sandbox::{entry::clock::with_clock_failure, EntryError};
    use isoplane_contracts::config::LifecycleTier;

    let engine = engine();
    let lease = serving(&engine, &product(&engine));
    let (mut request, resources, _) = request(&lease);
    let store = WasmSandbox::activate(&lease, &mut request, None).unwrap();

    let active = WasmSandbox::claim(&store).expect("first reservation");
    with_clock_failure(0, || {
        assert_eq!(WasmSandbox::claim(&store).err(), Some(EntryError::Busy));
        drop(active);
        assert_eq!(
            WasmSandbox::claim(&store).err(),
            Some(EntryError::ClockUnavailable)
        );
        assert_eq!(store.state(), LifecycleTier::Parked);
        assert_eq!(store.parks(), 0);
        assert_eq!(resources.releases.load(Ordering::Acquire), 0);
        store.discard();
        assert_eq!(
            WasmSandbox::claim(&store).err(),
            Some(EntryError::Discarded)
        );
    });
}

#[test]
fn a_slice_permit_already_holds_its_start_reading() {
    use crate::wasm_sandbox::{entry::clock::at, Metering, SliceEntry};
    use isoplane_contracts::guest::result::ResultRecord;

    let engine = engine();
    let lease = serving(&engine, &product(&engine));
    let (mut request, _, _) = request(&lease);
    let store = WasmSandbox::activate(&lease, &mut request, None).unwrap();
    let permit = at(120, || WasmSandbox::claim(&store)).expect("read start before accepting work");
    let result = at(470, || {
        WasmSandbox::run(
            permit,
            SliceEntry::Resume {
                dispatch: DispatchId::from_number(1),
                operation: 2.into(),
                result: &ResultRecord::Ok(vec![]),
            },
            RemainingBudget::default(),
        )
    });
    assert_eq!(result.completion, Completion::Done);
    assert_eq!(
        result.occupancy_ns, 350,
        "the interval must start at the claim even if the clock advances before entry"
    );
    assert_eq!(result.occupancy_measurement, Metering::Complete);
    assert_eq!(result.memory_high_water_bytes, 2 * 65536);
}
