//! A real runtime and application cross deployment, execution, private
//! publication and restart through their separate production authorities.
#![cfg(unix)]

use isoplane_contracts::{
    capacity::{
        CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
    },
    config::{AppManifest, GuestMemoryBytes},
    identity::RuntimeVersion,
    lifecycle::{ApplicationLifecycle, PreparationReport, TemplateScope},
};
use isoplane_execution::execution_engine::ExecutionEngine;
use isoplane_local::{
    artifacts::LocalArtifactStore,
    catalog::{
        AdmittedPackage, DeploymentInstallation, DeploymentRecords, InstallationError,
        InstallationLease, InstallationRequest, LocalApplicationCatalog, OfflineSelection,
        StagedRevision,
    },
};
use isoplane_providers::application_metadata_source::{ApplicationMetadataSource, LookupError};
use isoplane_providers::artifact_manager::{ArtifactError, ArtifactManager, Executable};
use isoplane_runtime_build::compilation_cache::Compiler;
use isoplane_sandbox::wasm_sandbox::{
    ModuleInput, NetworkAuthority, PreparationNetwork, SandboxProfile, WasmSandbox,
};
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

struct Capacity;
#[async_trait::async_trait]
impl ExecutionCapacity for Capacity {
    async fn reserve(
        &self,
        _: CapacityRequest,
        _: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        Ok(CapacityLease::hold(()))
    }
}

struct Site {
    directory: tempfile::TempDir,
    install: DeploymentInstallation,
}

fn engine() -> Arc<WasmSandbox> {
    Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 4,
            guard_size_bytes: 2 << 20,
            ..Default::default()
        })
        .unwrap(),
    )
}

impl Site {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let install = DeploymentInstallation::configured("owner", vec![]).unwrap();
        Self { directory, install }
    }
    fn root(&self) -> std::path::PathBuf {
        self.directory.path().join("installation")
    }
    fn begin(&self) -> Result<InstallationLease, InstallationError> {
        // SAFETY: the installation is fresh and private. Only production
        // compilation and publication create native bytes under its root.
        unsafe { self.install.begin(&self.root()) }
    }
    fn records(&self) -> DeploymentRecords {
        DeploymentRecords::open(&self.root()).unwrap()
    }
    async fn stage(&self, lease: &InstallationLease) -> StagedRevision {
        let mut policy: AppManifest = serde_json::from_str(r#"{"name":"example"}"#).unwrap();
        policy.guest_memory_bytes = Some(GuestMemoryBytes::new(4 << 20).unwrap());
        let wasm = isoplane_harness::preparation::staged_guest(
            "",
            "(i32.store (i32.const 8) (i32.const 17))",
            "(i32.store (i32.const 12) (i32.const 37))",
        );
        let package = AdmittedPackage {
            runtime: RuntimeVersion::SharedRuntime {
                sdk_version: "test-runtime".into(),
            },
            module: ModuleInput::new(&wasm),
            files: Default::default(),
        };
        // SAFETY: the cache is private to this site. Only the runtime
        // builder can create entries there.
        let compiler =
            unsafe { Compiler::from_trusted_directory(self.root().join("artifacts")).unwrap() };
        let request = InstallationRequest {
            network: PreparationNetwork {
                tenant: "owner".into(),
                allowlist: None,
                destinations: NetworkAuthority::Public {
                    baseline: Default::default(),
                    exceptions: vec![],
                },
                limits: Default::default(),
                native_handles: 16,
                pending_futures: 8,
                open_connections: 4,
                buffered_bytes: 1024,
            },
            provision: isoplane_local::artifacts::RuntimeProvision::Local(compiler),
            policy,
            limits: Default::default(),
            engine: engine(),
        };
        self.install.stage(lease, package, request).await.unwrap()
    }
}

async fn prepare(stage: &StagedRevision) -> PreparationReport {
    let lifecycle = ExecutionEngine::producer(Arc::new(Capacity), stage.artifacts());
    let report = lifecycle.prepare(stage.revision(), stage.runtime()).await;
    lifecycle.close().await;
    report.unwrap()
}

fn artifacts(root: &Path) -> usize {
    std::fs::read_dir(root.join("registry"))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_str().unwrap().starts_with("artifact-"))
        .count()
}

#[tokio::test]
async fn private_staging_does_not_compile_and_an_offline_receipt_loads_after_restart() {
    let site = Site::new();
    let lease = site.begin().unwrap();
    assert!(matches!(site.begin(), Err(InstallationError::Busy)));
    let stage = site.stage(&lease).await;
    let revision = stage.revision().clone();
    let runtime = stage.runtime().clone();
    let provider = stage.artifacts();
    let wrong = isoplane_contracts::identity::Revision::new("unrelated", "other");
    assert!(matches!(
        provider.executable(&wrong, &runtime).await,
        Err(ArtifactError::Denied)
    ));
    assert_eq!(
        std::fs::read_dir(site.root().join("artifacts"))
            .unwrap()
            .count(),
        0
    );
    let report = prepare(&stage).await;
    assert!(!report.reused && report.stages.publish_ms.is_some());
    assert_eq!(report.template.scope, TemplateScope::Installation);
    assert_eq!(artifacts(&site.root()), 1);
    assert!(matches!(
        LocalApplicationCatalog::startup(&site.records(), "owner", &["example"])
            .selected()
            .await,
        Err(LookupError::Unknown)
    ));
    let reused = prepare(&stage).await;
    assert!(reused.reused && reused.stages.publish_ms.is_none());
    let outcome = site
        .install
        .select_offline(&lease, stage, &report.template, &CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(outcome, OfflineSelection::Committed));
    assert!(matches!(
        provider.executable(&revision, &runtime).await,
        Err(ArtifactError::Denied)
    ));
    drop(lease);
    drop(
        site.begin()
            .expect("a released provider must no longer keep the producer lock"),
    );
    drop(provider);
    let records = site.records();
    let pin = LocalApplicationCatalog::startup(&records, "owner", &["example"])
        .selected()
        .await
        .unwrap()
        .pop()
        .unwrap()
        .backing;
    // SAFETY: only the installation under test supplied this registry.
    let reader = unsafe {
        LocalArtifactStore::installed(&records, "owner", engine(), Default::default()).unwrap()
    };
    assert!(matches!(
        reader.executable(&revision, &runtime).await,
        Ok(Executable::Unprepared)
    ));
    let offered = reader.offer(pin).unwrap();
    let Executable::Ready(image) = reader.executable(&revision, &runtime).await.unwrap() else {
        panic!("the selected release must load");
    };
    drop(offered);
    assert_eq!(image.reference, report.template);
    assert_eq!(image.image.revision(), &revision);
    assert!(matches!(
        reader.executable(&revision, &runtime).await,
        Ok(Executable::Ready(_))
    ));
    drop(image);
    assert!(matches!(
        reader.executable(&revision, &runtime).await,
        Ok(Executable::Unprepared)
    ));
}

#[tokio::test]
async fn wrong_receipts_and_cancelled_handoffs_leave_no_selection() {
    let site = Site::new();
    for cancelled in [false, true] {
        let lease = site.begin().unwrap();
        let stage = site.stage(&lease).await;
        let mut receipt = prepare(&stage).await.template;
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel()
        } else {
            receipt.manifest_sha256[0] ^= 1
        }
        let result = site
            .install
            .select_offline(&lease, stage, &receipt, &cancel)
            .await;
        if cancelled {
            assert!(matches!(result, Err(InstallationError::Cancelled)));
        } else {
            assert!(matches!(result, Err(InstallationError::Stale)));
        }
        drop(lease);
        assert_eq!(artifacts(&site.root()), 0);
        assert!(matches!(
            LocalApplicationCatalog::startup(&site.records(), "owner", &["example"])
                .selected()
                .await,
            Err(LookupError::Unknown)
        ));
    }
}

#[tokio::test]
async fn a_delayed_live_handoff_can_pin_the_receipt_and_cannot_fall_back_to_offline() {
    let site = Site::new();
    let lease = site.begin().unwrap();
    let stage = site.stage(&lease).await;
    let report = prepare(&stage).await;
    let records = site.records();
    let _daemon = records.daemon().unwrap();
    let outcome = site
        .install
        .select_offline(&lease, stage, &report.template, &CancellationToken::new())
        .await
        .unwrap();
    let OfflineSelection::LiveOwner(receipt) = outcome else {
        panic!("active daemon")
    };
    assert!(matches!(site.begin(), Err(InstallationError::Busy)));
    drop(lease);
    assert_eq!(
        artifacts(&site.root()),
        1,
        "an unanswered exchange still needs its receipt"
    );
    let candidates = LocalApplicationCatalog::candidates(&records);
    // SAFETY: the installation and compiler belong to this site.
    let reader = unsafe {
        LocalArtifactStore::installed(&records, "owner", engine(), Default::default()).unwrap()
    };
    let first = candidates.candidate((*receipt).clone()).await.unwrap();
    drop(reader.offer(first).unwrap());
    let pin = candidates
        .candidate(*receipt)
        .await
        .expect("a retry after cancellation before registration must still find the receipt");
    assert_eq!(pin.receipt().template().unwrap(), report.template);
    assert!(matches!(
        LocalApplicationCatalog::startup(&records, "owner", &["example"])
            .selected()
            .await,
        Err(LookupError::Unknown)
    ));
}

#[tokio::test]
async fn stale_publication_is_refused_and_an_identical_capture_gets_the_same_receipt() {
    use isoplane_providers::artifact_manager::Capture;
    let site = Site::new();
    let lease = site.begin().unwrap();
    let stage = site.stage(&lease).await;
    let provider = stage.artifacts();
    let Executable::Inputs(inputs) = provider
        .executable(stage.revision(), stage.runtime())
        .await
        .unwrap()
    else {
        panic!("fresh revision needs private initialization inputs")
    };
    let capture = || async {
        let payload = isoplane_execution::execution_engine::testing::capture(
            inputs.bundle.clone(),
            inputs.settings.configuration().clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        Capture {
            revision: stage.revision().clone(),
            runtime: stage.runtime().clone(),
            payload,
        }
    };
    let expected = inputs.condition.clone();
    let mut stale = expected.clone();
    stale.record_version += 1;
    assert_eq!(
        provider.publish(capture().await, stale.clone()).await,
        Err(ArtifactError::Conflict)
    );
    assert_eq!(artifacts(&site.root()), 0);
    let first = provider
        .publish(capture().await, expected.clone())
        .await
        .unwrap();
    let second = provider.publish(capture().await, expected).await.unwrap();
    assert_eq!(first, second);
    assert_eq!(
        provider.publish(capture().await, stale).await,
        Err(ArtifactError::Conflict)
    );
    assert_eq!(artifacts(&site.root()), 1);
    assert_eq!(prepare(&stage).await.template, first);
}

#[tokio::test]
async fn a_corrupt_stored_base_refuses_readback_and_never_binds_the_reference() {
    let site = Site::new();
    let lease = site.begin().unwrap();
    let stage = site.stage(&lease).await;
    let provider = stage.artifacts();
    let Executable::Inputs(_) = provider
        .executable(stage.revision(), stage.runtime())
        .await
        .unwrap()
    else {
        panic!("preparation inputs")
    };
    let registry = site.root().join("registry");
    let path = std::fs::read_dir(&registry)
        .unwrap()
        .map(Result::unwrap)
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "sha256")
        })
        .unwrap();
    std::fs::write(path, [0; 32]).unwrap();
    let lifecycle = ExecutionEngine::producer(Arc::new(Capacity), stage.artifacts());
    let failure = lifecycle
        .prepare(stage.revision(), stage.runtime())
        .await
        .unwrap_err();
    lifecycle.close().await;
    assert_eq!(
        failure.phase,
        isoplane_contracts::lifecycle::PreparationPhase::Publish
    );
    assert_eq!(
        failure.cause,
        isoplane_contracts::lifecycle::LifecycleError::Verification
    );
    assert!(matches!(
        provider.executable(stage.revision(), stage.runtime()).await,
        Ok(Executable::Inputs(_))
    ));
    assert!(matches!(
        LocalApplicationCatalog::startup(&site.records(), "owner", &["example"])
            .selected()
            .await,
        Err(LookupError::Unknown)
    ));
    drop((stage, provider, lifecycle, lease));
    assert_eq!(artifacts(&site.root()), 0);
}

#[tokio::test]
async fn a_malformed_baseline_reference_is_refused_before_serving() {
    let site = Site::new();
    let lease = site.begin().unwrap();
    let stage = site.stage(&lease).await;
    let report = prepare(&stage).await;
    let selected = site
        .install
        .select_offline(&lease, stage, &report.template, &CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(selected, OfflineSelection::Committed));
    drop(lease);
    let records = site.records();
    let pin = LocalApplicationCatalog::startup(&records, "owner", &["example"])
        .selected()
        .await
        .unwrap()
        .pop()
        .unwrap()
        .backing;
    let link = site
        .root()
        .join("registry")
        .join(pin.receipt().artifact_key.as_str())
        .join("baseline");
    std::fs::write(link, "../elsewhere").unwrap();
    // SAFETY: only the installation supplied this registry. Its native
    // contents are intact. The reference is untrusted selection metadata.
    let reader =
        unsafe { LocalArtifactStore::installed(&records, "owner", engine(), Default::default()) }
            .unwrap();
    let offered = reader.offer(pin).unwrap();
    assert!(matches!(
        reader
            .executable(&report.template.revision, &report.template.runtime)
            .await,
        Err(ArtifactError::Corrupt)
    ));
    drop(offered);
    assert!(matches!(
        reader
            .executable(&report.template.revision, &report.template.runtime)
            .await,
        Ok(Executable::Unprepared)
    ));
}
