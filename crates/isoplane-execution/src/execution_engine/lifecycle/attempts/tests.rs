use super::*;
use crate::execution_engine::{ExecutionEngine, ServingImage};
use isoplane_contracts::{
    capacity::{CapacityError, CapacityLease, CapacityRequest, ReservationPolicy, WorkClass},
    config::{memory_ceiling_bytes, AppManifest, GuestMemoryBytes},
    identity::CodeTier,
    lifecycle::{
        PreparationFailure, PreparationPhase, PreparationStages, PublicationFailure, TemplateScope,
    },
};
use isoplane_providers::{
    application_secret_source::SettingsSnapshot,
    artifact_manager::{
        ArtifactError, ArtifactManager, Capture, Executable, PreparationInputs, TemplateLease,
    },
};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBase, ApplicationBundle, ApplicationCapture, ApplicationPlan, CaptureError,
    ModuleInput, SandboxProfile, ServingTemplate, WasmSandbox,
};
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use tokio::sync::{Notify, Semaphore};

#[derive(Default)]
struct Counts {
    stores: AtomicUsize,
    workers: AtomicUsize,
    memory: AtomicUsize,
    turns: AtomicUsize,
}

struct Grant(Arc<Counts>, bool);

impl Drop for Grant {
    fn drop(&mut self) {
        let counter = if self.1 {
            &self.0.memory
        } else {
            &self.0.workers
        };
        assert_eq!(counter.fetch_sub(1, Ordering::AcqRel), 1);
    }
}

struct Capacity {
    counts: Arc<Counts>,
    asked: Notify,
    permits: Semaphore,
}

#[async_trait::async_trait]
impl ExecutionCapacity for Capacity {
    async fn reserve(
        &self,
        request: CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        assert!(matches!(policy, ReservationPolicy::Wait(Some(_))));
        let counts = &self.counts;
        let memory = match request {
            CapacityRequest::Memory {
                instance: None,
                bytes,
                ..
            } => {
                assert_eq!(bytes, memory_ceiling_bytes(4 << 20));
                assert_eq!(counts.memory.fetch_add(1, Ordering::AcqRel), 0);
                counts.stores.fetch_add(1, Ordering::AcqRel);
                true
            }
            CapacityRequest::WorkerTurn {
                work: WorkClass::Preparation,
                ..
            } => {
                assert_eq!(counts.memory.load(Ordering::Acquire), 1);
                assert_eq!(counts.workers.load(Ordering::Acquire), 0);
                self.asked.notify_one();
                self.permits.acquire().await.unwrap().forget();
                counts.turns.fetch_add(1, Ordering::AcqRel);
                assert_eq!(counts.workers.fetch_add(1, Ordering::AcqRel), 0);
                false
            }
            _ => panic!("the initializer cannot consume serving reservations"),
        };
        Ok(CapacityLease::hold(Grant(counts.clone(), memory)))
    }
}

struct Images {
    plan: ApplicationPlan,
    settings: SettingsSnapshot,
    policy: AppManifest,
    writable: Notify,
    writing: Notify,
    published: Mutex<Option<Arc<ServingImage>>>,
    writes: AtomicUsize,
    stale: AtomicBool,
    conflict: AtomicBool,
    winner_unavailable: AtomicBool,
    fail_publish: AtomicBool,
    _directory: tempfile::TempDir,
}

#[async_trait::async_trait]
impl ArtifactManager<Arc<ServingTemplate>, ApplicationPlan, ApplicationCapture> for Images {
    async fn executable(
        &self,
        _: &Revision,
        _: &RuntimeVersion,
    ) -> Result<Executable<Arc<ServingTemplate>, ApplicationPlan>, ArtifactError> {
        if let Some(lease) = self.published.lock().clone() {
            if self.winner_unavailable.swap(false, Ordering::AcqRel) {
                return Err(ArtifactError::Unavailable);
            }
            return Ok(Executable::Ready(lease));
        }
        let mut condition = self.plan.condition(&self.settings, 1).unwrap();
        if self.stale.load(Ordering::Acquire) {
            condition.initialization[0] ^= 1;
        }
        Ok(Executable::Inputs(Box::new(PreparationInputs {
            owner: "private".into(),
            policy: self.policy.clone(),
            settings: self.settings.clone(),
            condition,
            bundle: self.plan.clone(),
        })))
    }

    async fn publish(
        &self,
        capture: Capture<ApplicationCapture>,
        expected: PublicationCondition,
    ) -> Result<TemplateReference, ArtifactError> {
        assert_eq!(expected, self.plan.condition(&self.settings, 1).unwrap());
        assert_eq!(capture.revision, expected.revision);
        assert_eq!(capture.runtime, expected.runtime);
        self.writes.fetch_add(1, Ordering::AcqRel);
        self.writing.notify_one();
        self.writable.notified().await;
        if self.fail_publish.load(Ordering::Acquire) {
            return Err(ArtifactError::Storage);
        }
        let (product, template) = capture.payload.into_parts();
        assert_eq!(template.fixture().memory_image_arc().to_dense()[32], 42);
        let reference = TemplateReference {
            revision: capture.revision.clone(),
            runtime: capture.runtime,
            settings: self.settings.epoch().session_digest(),
            manifest_sha256: product.manifest_sha256(),
            scope: TemplateScope::Session,
        };
        *self.published.lock() = Some(Arc::new(ServingTemplate::prepared(
            TemplateLease {
                reference: reference.clone(),
                owner: "private".into(),
                policy: self.policy.clone(),
                grant: self
                    .settings
                    .authorize("private", &capture.revision)
                    .unwrap(),
                tier: CodeTier::Fast,
                image: template,
            },
            self.plan.base.sandbox().clone(),
            None,
        )?));
        if self.conflict.load(Ordering::Acquire) {
            return Err(ArtifactError::Conflict);
        }
        Ok(reference)
    }
}

struct Fixture {
    access: PreparationAccess,
    capacity: Arc<Capacity>,
    images: Arc<Images>,
}

impl Fixture {
    fn new(body: &str) -> Self {
        let bytes = wat::parse_str(format!(
            r#"(module
            (memory (export "memory") 1 64)
            (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 2048)
            (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
            (func (export "isoplane_initialize") (result i64)
                (i32.store (i32.const 32) (i32.const 42)) {body}))"#
        ))
        .unwrap();
        let module = ModuleInput::new(&bytes);
        let target = SandboxProfile {
            max_instances: 4,
            max_memory_bytes: memory_ceiling_bytes(4 << 20),
            guard_size_bytes: 2 << 20,
            ..Default::default()
        };
        let sandbox = Arc::new(WasmSandbox::new(target.clone()).unwrap());
        let mut policy: AppManifest = serde_json::from_str(r#"{"name":"app"}"#).unwrap();
        policy.guest_memory_bytes = Some(GuestMemoryBytes::new(4 << 20).unwrap());
        let bundle = ApplicationBundle::new(
            module.clone(),
            target,
            RuntimeVersion::RawWasm,
            &policy,
            Default::default(),
            None,
            Default::default(),
        );
        let admitted = sandbox
            .admit_module(module, &bundle.runtime.policy)
            .unwrap();
        let code = sandbox.compile_fixture(admitted.compiler_input()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let plan = ApplicationPlan {
            bundle,
            base: ApplicationBase::Whole {
                sandbox,
                code,
                compiled: true,
            },
            storage: directory.path().into(),
        };
        let settings = SettingsSnapshot::freeze(
            "private",
            Revision::new("app", "v1"),
            Default::default(),
            vec![],
        )
        .unwrap();
        let capacity = Arc::new(Capacity {
            counts: Default::default(),
            asked: Notify::new(),
            permits: Semaphore::new(0),
        });
        let images = Arc::new(Images {
            plan,
            policy,
            settings,
            writable: Notify::new(),
            writing: Notify::new(),
            published: Mutex::new(None),
            writes: AtomicUsize::new(0),
            stale: AtomicBool::new(false),
            conflict: AtomicBool::new(false),
            winner_unavailable: AtomicBool::new(false),
            fail_publish: AtomicBool::new(false),
            _directory: directory,
        });
        let access = ExecutionEngine::producer(
            capacity.clone(),
            images.clone(),
            Arc::new(isoplane_sandbox::wasm_sandbox::NetworkAuthority::system),
            &CancellationToken::new(),
        );
        Self {
            access,
            capacity,
            images,
        }
    }

    async fn prepare(&self) -> PreparationResult {
        self.access
            .prepare(self.images.settings.revision(), &RuntimeVersion::RawWasm)
            .await
    }

    fn assert_counts(&self, stores: usize, turns: usize, writes: usize) {
        let counts = &self.capacity.counts;
        assert_eq!(counts.stores.load(Ordering::Acquire), stores);
        assert_eq!(counts.turns.load(Ordering::Acquire), turns);
        assert_eq!(counts.memory.load(Ordering::Acquire), 0);
        assert_eq!(counts.workers.load(Ordering::Acquire), 0);
        assert_eq!(self.images.writes.load(Ordering::Acquire), writes);
    }
}

async fn bounded<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), work)
        .await
        .expect("attempt stalled")
}

#[tokio::test]
async fn the_last_waiter_owns_cancellation_until_publication() {
    let f = Fixture::new("i64.const 0");
    let mut first = Box::pin(f.prepare());
    let mut other = Box::pin(f.prepare());
    assert!(futures::poll!(&mut first).is_pending());
    bounded(f.capacity.asked.notified()).await;
    assert!(futures::poll!(&mut other).is_pending());
    drop(first);
    f.capacity.permits.add_permits(2);
    bounded(f.images.writing.notified()).await;
    f.assert_counts(1, 2, 1);
    drop(other);
    let mut closing = Box::pin(f.access.close());
    assert!(
        futures::poll!(&mut closing).is_pending(),
        "a committed writer still owns its work"
    );
    f.images.writable.notify_one();
    bounded(closing).await;
    assert!(f.images.published.lock().is_some());
    assert_eq!(
        f.prepare().await.unwrap_err().cause,
        LifecycleError::Stopped
    );
    f.assert_counts(1, 2, 1);
}

#[tokio::test]
async fn abandoning_the_last_waiter_aborts_before_guest_entry() {
    let f = Fixture::new("i64.const 0");
    let mut only = Box::pin(f.prepare());
    assert!(futures::poll!(&mut only).is_pending());
    bounded(f.capacity.asked.notified()).await;
    let mut outcome = f
        .access
        .lifecycle
        .scope
        .active
        .lock()
        .values()
        .next()
        .unwrap()
        .outcome
        .subscribe();
    drop(only);
    bounded(outcome.changed()).await.unwrap();
    assert!(matches!(
        &*outcome.borrow(),
        Some(Err(PreparationFailure {
            cause: LifecycleError::Stopped,
            ..
        }))
    ));
    assert_eq!(
        f.capacity.counts.memory.load(Ordering::Acquire),
        0,
        "the unstarted turn released its memory"
    );
    f.assert_counts(1, 0, 0);
    f.capacity.permits.add_permits(2);
    f.images.writable.notify_one();
    bounded(f.prepare()).await.unwrap();
    f.assert_counts(2, 2, 1);
}

#[tokio::test]
async fn stale_inputs_never_run_and_a_published_winner_is_not_reinitialized() {
    let f = Fixture::new("i64.const 0");
    f.images.stale.store(true, Ordering::Release);
    assert_eq!(f.prepare().await.unwrap_err().cause, LifecycleError::Stale);
    f.assert_counts(0, 0, 0);
    f.images.stale.store(false, Ordering::Release);
    f.images.conflict.store(true, Ordering::Release);
    // The winner is committed, but the first attempt to read it fails.
    f.images.winner_unavailable.store(true, Ordering::Release);
    f.images.writable.notify_one();
    f.capacity.permits.add_permits(2);
    let a = bounded(f.prepare()).await.unwrap();
    let b = bounded(f.prepare()).await.unwrap();
    assert_eq!(a.template, b.template);
    assert!(a.reused && b.reused);
    assert!(a.occupied.is_some());
    assert!(a.stages.preinit_ms.is_some() && a.stages.publish_ms.is_some());
    assert_eq!(b.stages, PreparationStages::default());
    assert!(b.occupied.is_none(), "no initialization was needed");
    assert!(matches!(
        f.access
            .register(
                &b.template.revision,
                b.template.clone(),
                RegistrationSource::Candidate
            )
            .await,
        Err(LifecycleError::Denied)
    ));
    f.assert_counts(1, 2, 1);
}

#[tokio::test]
async fn closing_the_producer_interrupts_a_pending_lookup_before_its_next_retry() {
    let f = Fixture::new("i64.const 0");
    f.capacity.permits.add_permits(2);
    f.images.writable.notify_one();
    bounded(f.prepare()).await.unwrap();

    tokio::time::pause();
    f.images.winner_unavailable.store(true, Ordering::Release);
    let mut lookup = std::pin::pin!(f.prepare());
    assert!(futures::poll!(&mut lookup).is_pending());
    f.access.close().await;
    assert!(matches!(
        futures::poll!(&mut lookup),
        std::task::Poll::Ready(Err(PreparationFailure {
            cause: LifecycleError::Stopped,
            ..
        }))
    ));
}

#[tokio::test]
async fn a_pending_turn_without_any_wake_cannot_publish() {
    let f = Fixture::new("i64.const 1");
    f.capacity.permits.add_permits(1);
    let failure = bounded(f.prepare()).await.unwrap_err();
    assert_eq!(failure.cause, LifecycleError::Initialization);
    assert_eq!(failure.phase, PreparationPhase::Preinit);
    assert_eq!(failure.stages, PreparationStages::default());
    assert!(matches!(
        failure.diagnostic.as_deref(),
        Some(CaptureError::NoWake)
    ));
    f.assert_counts(1, 1, 0);
}

#[tokio::test]
async fn duplicate_callers_observe_one_capture_and_the_same_measurements() {
    let f = Fixture::new("i64.const 0");
    f.capacity.permits.add_permits(2);
    f.images.writable.notify_one();
    let (a, b) = bounded(async { tokio::join!(f.prepare(), f.prepare()) }).await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.template, b.template);
    assert!(a.occupied.is_some_and(|value| !value.is_zero()));
    assert_eq!((a.occupied, a.elapsed), (b.occupied, b.elapsed));
    assert_eq!(a.stages, b.stages);
    assert!(!a.reused);
    assert!(
        a.stages.preinit_ms.is_some()
            && a.stages.prepared_encoding_ms.is_some()
            && a.stages.publish_ms.is_some()
    );
    f.assert_counts(1, 2, 1);
}

#[tokio::test]
async fn publication_refusal_exposes_only_the_completed_measurements() {
    let f = Fixture::new("i64.const 0");
    f.capacity.permits.add_permits(2);
    f.images.writable.notify_one();
    f.images.fail_publish.store(true, Ordering::Release);
    let failure = bounded(f.prepare()).await.unwrap_err();
    assert_eq!(
        failure.cause,
        LifecycleError::Publication(PublicationFailure::Storage)
    );
    assert_eq!(failure.phase, PreparationPhase::Publish);
    assert!(failure.stages.preinit_ms.is_some() && failure.stages.prepared_encoding_ms.is_some());
    assert_eq!(failure.stages.publish_ms, None);
    assert!(f.images.published.lock().is_none());
    f.assert_counts(1, 2, 1);
}
