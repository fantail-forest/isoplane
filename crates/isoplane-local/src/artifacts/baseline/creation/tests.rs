use super::*;
use isoplane_contracts::{
    config::{AppManifest, GuestMemoryBytes},
    identity::RuntimeVersion,
};
use isoplane_sandbox::wasm_sandbox::WasmSandbox;
use isoplane_sandbox::wasm_sandbox::{ApplicationBundle, ModuleInput, SandboxProfile};

fn request() -> BaselineRequest {
    let bytes = wat::parse_str(r#"(module
        (memory (export "memory") 1 64)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 2048)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_initialize_runtime") (result i64) (i32.store (i32.const 4) (i32.const 17)) i64.const 0)
        (func (export "isoplane_initialize") (result i64) unreachable))"#).unwrap();
    let mut manifest: AppManifest = serde_json::from_str(r#"{"name":"local"}"#).unwrap();
    manifest.guest_memory_bytes = Some(GuestMemoryBytes::new(4 << 20).unwrap());
    let engine = SandboxProfile {
        max_instances: 4,
        guard_size_bytes: 2 << 20,
        ..Default::default()
    };
    ApplicationBundle::new(
        ModuleInput::new(&bytes),
        engine,
        RuntimeVersion::SharedRuntime {
            sdk_version: "test".to_owned(),
        },
        &manifest,
        Default::default(),
        None,
        Default::default(),
    )
    .baseline()
}

fn cache(root: &std::path::Path, request: &BaselineRequest) -> LocalBaselineCache {
    let engine = Arc::new(WasmSandbox::new(request.source.engine.clone()).unwrap());
    // SAFETY: each test owns a fresh private installation. Only the local
    // compiler and publisher can create an image there.
    unsafe {
        let compiler = NativeStorage::from_trusted_directory(root.join("compiler")).unwrap();
        LocalBaselineCache::installed(
            engine,
            &root.join("registry"),
            crate::artifacts::RuntimeProvision::Local(compiler),
        )
        .unwrap()
    }
}

#[test]
fn simultaneous_misses_build_once_and_never_run_the_application() {
    let root = tempfile::tempdir().unwrap();
    let request = request();
    let a = cache(root.path(), &request);
    let b = cache(root.path(), &request);
    // The preceding creator must be able to check for a visible result
    // and release its lock, even with only one storage worker.
    let entry = a.entry(&request.source.identity().unwrap());
    let previous = entry.open().unwrap();
    fs4::FileExt::try_lock(&previous).unwrap();
    let reconcile = async move {
        let visible = tokio::task::spawn_blocking(move || directory::present(&entry.directory))
            .await
            .unwrap()
            .unwrap();
        assert!(!visible);
        drop(previous);
    };
    let (a, b, ()) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                tokio::join!(
                    biased;
                    a.acquire(request.clone()),
                    b.acquire(request.clone()),
                    reconcile
                )
            })
            .await
            .expect("one writer must release both readers")
        });
    let ((a, _), (b, _)) = (a.unwrap(), b.unwrap());
    assert_ne!(a.compiled, b.compiled);
    assert_eq!(a.image.identity(), b.image.identity());
    assert!(a
        .image
        .restored()
        .fixture()
        .memory_image_arc()
        .page_eq(0, &[0, 0, 0, 0, 17]));
}

#[tokio::test]
async fn an_installed_receipt_prohibits_rebuilding_even_after_all_backing_disappears() {
    let root = tempfile::tempdir().unwrap();
    let request = request();
    let cache = cache(root.path(), &request);
    let entry = cache.entry(&request.source.identity().unwrap());
    let (original, _) = cache.acquire(request.clone()).await.unwrap();
    assert!(original.compiled);
    assert!(fs4::FileExt::try_lock(&entry.open().unwrap()).is_err());
    drop(original);
    let moved = root.path().join("lost");
    std::fs::rename(&entry.directory, &moved).unwrap();
    assert!(matches!(
        cache.acquire(request.clone()).await,
        Err(ArtifactError::Missing)
    ));
    assert!(!entry.directory.exists());
    std::fs::rename(&moved, &entry.directory).unwrap();
    let receipt = entry.receipt.as_ref().unwrap();
    std::fs::write(receipt, [0u8; 32]).unwrap();
    assert!(matches!(
        cache.acquire(request).await,
        Err(ArtifactError::Corrupt)
    ));
    assert_eq!(std::fs::read(receipt).unwrap(), [0u8; 32]);
}

#[tokio::test]
async fn a_remaining_application_reference_blocks_rebuilding_a_lost_baseline() {
    let root = tempfile::tempdir().unwrap();
    let request = request();
    let cache = cache(root.path(), &request);
    let entry = cache.entry(&request.source.identity().unwrap());
    let application = root.path().join("registry/artifact-test");
    crate::protected::directory(&application).unwrap();
    let name = entry.directory.file_name().unwrap().to_str().unwrap();
    crate::protected::write_new(&application.join("baseline"), name.as_bytes()).unwrap();
    assert!(matches!(
        cache.acquire(request).await,
        Err(ArtifactError::Missing)
    ));
    assert!(!entry.directory.exists());
}

#[tokio::test]
async fn private_project_cache_can_recover_without_replacing_a_live_mapping() {
    use isoplane_runtime_build::testing::{Retention, StorageKey, RUNTIME_CACHE_BYTES};
    let root = tempfile::tempdir().unwrap();
    let request = request();
    let retention = Retention::new(root.path().join("private"), RUNTIME_CACHE_BYTES).unwrap();
    let key = StorageKey(request.source.identity().unwrap().digest());
    let lease = Arc::new(retention.lease(key).unwrap());
    let directory = lease.directory().join("baseline");
    let engine = Arc::new(WasmSandbox::new(request.source.engine.clone()).unwrap());
    // SAFETY: this private directory was just created. The test only
    // replaces unleased non-code metadata to simulate cache corruption.
    let cache = unsafe { LocalBaselineCache::project(engine, lease) };
    assert!(cache.acquire(request.clone()).await.unwrap().0.compiled);
    assert!(!cache.acquire(request.clone()).await.unwrap().0.compiled);
    std::fs::write(directory.join("manifest.bin"), b"truncated").unwrap();
    let (recovered, _) = cache.acquire(request).await.unwrap();
    assert!(recovered.compiled);
    assert!(recovered
        .image
        .restored()
        .fixture()
        .memory_image_arc()
        .page_eq(0, &[0, 0, 0, 0, 17]));
}

#[cfg(feature = "offline-publication")]
mod release;
