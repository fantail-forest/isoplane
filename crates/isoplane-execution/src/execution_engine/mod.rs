//! Invocation admission, guest scheduling and deployment lifecycle for one host.
//!
//! Only an accepted invocation can reach the live scheduler. Admission and
//! delivery use separate ownership from terminal execution. Registration
//! identity stays pinned through placement, completion and reclamation.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::config::AppManifest;
use isoplane_contracts::guest::invocation::{DispatchKind, DispatchRecord};
use isoplane_contracts::guest::status::{PollStatus, TrapCode};
use isoplane_sandbox::wasm_sandbox::{Completion, RemainingBudget, SliceReport};

use isoplane_sandbox::wasm_sandbox::WasmSandbox;
use {
    isoplane_sandbox::wasm_sandbox::EntryError, isoplane_sandbox::wasm_sandbox::SliceEntry,
    isoplane_sandbox::wasm_sandbox::SlicePermit,
};

pub use accounting::statistics::{ExecutionCounters, ExecutionSnapshot};
use accounting::{statistics::ExecutionMetrics, ApplicationUsage};
use completion::disposition::{decide, evict, warm, DispatchEnd};
use instances::idle::{Allocation, IdleInstances};
use instances::resident::{LifecycleTier, ResidentInstance, TransitionError};
#[cfg(any(test, feature = "test-util"))]
use isoplane_sandbox::wasm_sandbox::image::InstanceSource;
use isoplane_sandbox::wasm_sandbox::image::ServingTemplate;
use operations::PendingOperations;
pub use route_breaker::RouteBreakerConfig;
use route_breaker::{RouteBreaker, RouteKeyId};
use state::index::ShardedMap;
pub use state::scope::ExecutionServices;
use state::scope::{InstanceExecution, OperationRuntime, ReadySignal};

mod accounting;
mod admission;
mod background;
mod callbacks;
mod completion;
mod first_activation;
mod instances;
mod lifecycle;
mod operations;
mod preparation;
pub use lifecycle::PreparationAccess;
pub use preparation::PreparationArtifacts;
mod reclamation;
mod route_breaker;
mod scheduling;
mod shutdown;
pub use shutdown::ShutdownStatus;
mod state;

#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::api::{DebugCapability, DebugModule, DEBUG_BUDGET_MS};
#[cfg(feature = "local-debug")]
pub use lifecycle::DebugRegistration;
pub use reclamation::ReclaimProgress;
pub use scheduling::parallelism::ThreadAllocation;

#[cfg(test)]
use admission::request::RequestRoute;
use admission::request::{answer, InvocationReply};
use completion::{BoundaryAction, InvocationCompletion, InvocationOwner, TerminalReason};
use instances::{InstanceManager, Removal};
use isoplane_contracts::identity::{InstanceId, Revision};
use lifecycle::{DeploymentLifecycle, Registration};
use scheduling::notifications::ScheduleNotification;
use scheduling::workers::IN_FLIGHT;
use scheduling::{handoff_requested, SliceScheduler, Visit, WakeItem};
pub use state::artifacts::{ServingArtifacts, ServingImage};
use state::{
    HttpExchange, InFlight, InstanceLease, PlacementError, PlacementRequest, Resident,
    UnstartedCause, UnstartedInvocation,
};

/// Test drivers can exercise individual turns and inspect accounting. The
/// feature is unavailable in shipping builds.
#[cfg(any(test, feature = "test-util"))]
pub mod testing {
    pub fn capacity(
        cfg: &super::ExecutionConfig,
    ) -> std::sync::Arc<dyn isoplane_contracts::capacity::ExecutionCapacity> {
        super::instances::test_capacity::TestCapacity::for_host(cfg)
    }

    /// Exercise the actual initializer and its reactor in isolation. Tests
    /// can vary the policy independently of the deployment manifest.
    pub async fn capture(
        plan: isoplane_sandbox::wasm_sandbox::image::application::ApplicationPlan,
        settings: isoplane_providers::application_secret_source::GuestSettings,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::image::application::ApplicationCapture,
        isoplane_sandbox::wasm_sandbox::api::CaptureError,
    > {
        let authority = super::instances::test_capacity::TestCapacity::for_host(
            &super::ExecutionConfig::default(),
        );
        super::preparation::TemplatePreparation::initialize(
            authority,
            super::Revision::new("fixture", "private"),
            plan,
            settings,
            cancel,
        )
        .await?
        .encode()
        .await
    }

    pub use super::accounting::{
        statistics::ExecutionMetrics, ApplicationUsage, OccupancyInterval,
    };
    pub use super::admission::request::{InvocationReply, RequestRoute};
    pub use super::operations::{
        PendingOperations, Ready, WakeTarget, INSTANCE_WORK, INVALID_FUTURE,
    };
    pub use super::reclamation::{ReclaimKind, ReclaimSample};
    #[cfg(feature = "test-util")]
    pub use super::scheduling::with_requested_handoff;
    pub use super::state::scope::{InstanceExecution, LivePlatform, OperationRuntime, ReadySignal};
    pub use super::state::{BackgroundTurn, ReadyWork, ScheduleResult};
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
/// Per-host limits, scheduling policy and operating budgets.
pub struct ExecutionConfig {
    #[serde(skip)]
    pub name: String,
    /// Maximum live instances for each application across its versions.
    pub instances_per_application: u32,
    /// Maximum concurrent HTTP request dispatches sharing one guest instance.
    pub requests_per_instance: std::num::NonZeroU16,
    /// The bound on concurrently Hot dispatches.
    pub exec_threads: usize,
    /// Async workers serving guest I/O and wake sources.
    pub reactor_threads: usize,
    /// Queued dispatch capacity contributed by each execution thread to the shared backlog.
    pub queue_depth_per_worker: usize,
    pub max_idle_per_module: usize,
    /// Per-instance byte cap for undelivered future payloads and read reservations.
    /// Reads wait for capacity; zero refuses nonempty results. Transport buffers
    /// and the guest heap are excluded.
    pub buffered_future_bytes: usize,
    /// High-water mark for queued HTTP response bytes; writes wait for readers.
    /// This does not limit the total size of a response.
    #[serde(skip)]
    pub response_queue_bytes: usize,
    /// Elapsed-time backstop for one slice, independent of occupancy.
    pub slice_wall_ms_cap: u32,
    /// How long a dispatch has to finish once its cancellation is requested,
    /// by its CPU budget or its client going away, before the host kills it,
    /// evicting its instance and failing every dispatch on it.
    pub cancellation_grace_ms: u64,
    /// Host resources retained on behalf of each guest instance.
    pub guest_resources: isoplane_sandbox::wasm_sandbox::resources::GuestResourceLimits,
    pub breaker: RouteBreakerConfig,
    pub sweep_interval_ms: u64,
    /// Stop a resident this long after the final active request finishes,
    /// including residents with no timers or other retained work.
    pub background_idle_limit_ms: u64,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        let threads =
            crate::execution_engine::scheduling::parallelism::ThreadAllocation::production();
        Self {
            name: "cell-0".into(),
            instances_per_application: 16,
            requests_per_instance: crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            exec_threads: threads.execution,
            reactor_threads: threads.reactor,
            queue_depth_per_worker: 64,
            max_idle_per_module: 64,
            buffered_future_bytes: 256 * 1024,
            response_queue_bytes: isoplane_contracts::streams::DEFAULT_RESPONSE_QUEUE_BYTES,
            slice_wall_ms_cap: 30_000,
            cancellation_grace_ms: 5_000,
            guest_resources: Default::default(),
            breaker: RouteBreakerConfig::default(),
            sweep_interval_ms: 250,
            background_idle_limit_ms: 5 * 60 * 1000,
        }
    }
}

impl ExecutionConfig {
    /// Local development and full-host tests use the local CPU allocation.
    pub fn local() -> Self {
        let threads = crate::execution_engine::scheduling::parallelism::ThreadAllocation::local();
        Self {
            exec_threads: threads.execution,
            reactor_threads: threads.reactor,
            ..Self::default()
        }
    }

    /// Validates settings for an executor driven by its own execution workers.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.exec_threads > 0, "exec_threads must be positive");
        anyhow::ensure!(self.reactor_threads > 0, "reactor_threads must be positive");
        anyhow::ensure!(
            self.queue_depth_per_worker > 0,
            "queue_depth_per_worker must be positive"
        );
        anyhow::ensure!(
            self.sweep_interval_ms > 0,
            "sweep_interval_ms must be positive"
        );
        anyhow::ensure!(
            self.background_idle_limit_ms > 0,
            "background_idle_limit_ms must be positive"
        );
        anyhow::ensure!(
            self.cancellation_grace_ms > 0,
            "cancellation_grace_ms must be positive"
        );
        Ok(())
    }
}

/// Shards for the active instance table.
const ACTIVE_SHARDS: usize = 256;

/// How often the sweeper re-warms the page cache of templates in use. Warming
/// a resident 76 MB template file took about 55 us, against 5.5 ms to read it,
/// so this costs next to nothing, and catches an eviction within the interval.
const TEMPLATE_WARM_INTERVAL_MS: u64 = 10_000;

/// Only the dedicated debugger constructor can select raw activation.
/// Backstops and worker counts configure execution, never authority.
enum EngineSource {
    Registered(Arc<ServingArtifacts>),
    #[cfg(feature = "local-debug")]
    Debug,
    #[cfg(any(test, feature = "test-util"))]
    Isolated,
}

impl EngineSource {
    fn reader(&self) -> Option<Arc<ServingArtifacts>> {
        match self {
            Self::Registered(images) => Some(images.clone()),
            #[cfg(feature = "local-debug")]
            Self::Debug => None,
            #[cfg(any(test, feature = "test-util"))]
            Self::Isolated => None,
        }
    }

    fn debug_only(&self) -> bool {
        #[cfg(feature = "local-debug")]
        {
            matches!(self, Self::Debug)
        }
        #[cfg(not(feature = "local-debug"))]
        {
            false
        }
    }
}

/// Owns the lifetime of registered application revisions and accepted work.
/// Callers submit invocations through [`isoplane_contracts::dispatch::InvocationDispatcher`].
pub struct ExecutionEngine {
    handle: Weak<ExecutionEngine>,
    reports: accounting::ExecutionReports,
    runtime: Option<tokio::runtime::Runtime>,
    scheduler: Arc<SliceScheduler>,
    instances: Arc<InstanceManager>,
    lifecycle: Arc<DeploymentLifecycle>,
    admission: admission::InvocationAdmission,
    completion: Arc<InvocationCompletion>,
    metrics: Arc<ExecutionMetrics>,
    shutdown: Arc<AtomicBool>,
    cleanup: tokio_util::task::TaskTracker,
    termination: tokio::sync::watch::Sender<Option<ShutdownStatus>>,
}

impl ExecutionEngine {
    /// Authorize production of private application images. This grants
    /// no dispatch, registration, selection or retirement authority.
    pub fn producer(
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        images: Arc<PreparationArtifacts>,
    ) -> PreparationAccess {
        PreparationAccess::new(capacity, images)
    }

    /// Start the host's scheduling pool against its shared resource authority.
    pub fn start(
        cfg: ExecutionConfig,
        services: Arc<ExecutionServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        observer: Arc<dyn isoplane_contracts::observation::ExecutionObserver>,
        images: Arc<ServingArtifacts>,
    ) -> anyhow::Result<Arc<Self>> {
        cfg.validate()?;
        Self::launch(
            cfg,
            services,
            capacity,
            observer,
            EngineSource::Registered(images),
        )
    }

    /// A debugger owns a dedicated pool with no installation or artifact
    /// reader. The backstop is chosen here and never changes a running pool.
    #[cfg(feature = "local-debug")]
    pub fn start_debug(
        mut cfg: ExecutionConfig,
        services: Arc<ExecutionServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        observer: Arc<dyn isoplane_contracts::observation::ExecutionObserver>,
    ) -> anyhow::Result<Arc<Self>> {
        cfg.slice_wall_ms_cap = DEBUG_BUDGET_MS;
        cfg.validate()?;
        Self::launch(cfg, services, capacity, observer, EngineSource::Debug)
    }

    #[cfg(feature = "local-debug")]
    pub fn register_debug(
        &self,
        capability: DebugCapability,
        module: DebugModule,
    ) -> Result<DebugRegistration, isoplane_contracts::lifecycle::LifecycleError> {
        self.lifecycle.stage_debug(capability, module)
    }

    fn launch(
        cfg: ExecutionConfig,
        services: Arc<ExecutionServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        observer: Arc<dyn isoplane_contracts::observation::ExecutionObserver>,
        source: EngineSource,
    ) -> anyhow::Result<Arc<Self>> {
        let sweep =
            (!source.debug_only()).then(|| Duration::from_millis(cfg.sweep_interval_ms.max(1)));
        let executor = Self::assemble(
            cfg,
            services,
            capacity,
            accounting::ExecutionReports(observer),
            source,
        )?;
        executor.scheduler.start_workers()?;
        if let Some(interval) = sweep {
            executor.instances.start_maintenance(interval)?;
        }
        Ok(executor)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn new(
        cfg: ExecutionConfig,
        services: Arc<ExecutionServices>,
    ) -> anyhow::Result<Arc<Self>> {
        let capacity = instances::test_capacity::TestCapacity::for_host(&cfg);
        Self::launch(
            cfg,
            services,
            capacity,
            accounting::ExecutionReports::default().0,
            EngineSource::Isolated,
        )
    }

    #[cfg(test)]
    fn build(cfg: ExecutionConfig, services: Arc<ExecutionServices>) -> anyhow::Result<Arc<Self>> {
        let capacity = instances::test_capacity::TestCapacity::for_host(&cfg);
        Self::assemble(
            cfg,
            services,
            capacity,
            Default::default(),
            EngineSource::Isolated,
        )
    }

    fn assemble(
        cfg: ExecutionConfig,
        services: Arc<ExecutionServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        reports: accounting::ExecutionReports,
        source: EngineSource,
    ) -> anyhow::Result<Arc<Self>> {
        #[cfg(test)]
        crate::test_events::install();
        anyhow::ensure!(
            cfg.response_queue_bytes > 0,
            "response_queue_bytes must be positive"
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(cfg.reactor_threads)
            .thread_name(format!("{}-reactor", cfg.name))
            .enable_all()
            .build()?;

        let metrics = Arc::new(ExecutionMetrics::new());
        let queue = Arc::new(scheduling::ReadyQueue::for_host(
            cfg.queue_depth_per_worker,
            cfg.exec_threads,
            metrics.clone(),
        ));
        let residents = Arc::new(instances::Residents::default());
        let shutdown = Arc::new(AtomicBool::new(false));
        let futures = Arc::new(PendingOperations::new(cfg.buffered_future_bytes));

        let wake = ScheduleNotification::for_host(
            &queue,
            &residents,
            futures.readiness(),
            #[cfg(any(test, feature = "test-util"))]
            metrics.clone(),
        );
        let rt = Arc::new(OperationRuntime::new(
            services,
            futures.clone(),
            wake.clone(),
            runtime.handle().clone(),
            #[cfg(any(test, feature = "test-util"))]
            metrics.clone(),
        ));

        let cleanup = tokio_util::task::TaskTracker::new();
        let tasks = state::tasks::TaskScope::new(
            queue.cancellation(),
            shutdown.clone(),
            cleanup.clone(),
            runtime.handle().clone(),
        );
        let images = source.reader();
        let instances = InstanceManager::new(
            &cfg,
            rt,
            residents,
            metrics.clone(),
            instances::PlacementProviders {
                capacity: capacity.clone(),
                source,
            },
            tasks.clone(),
            queue.return_port(),
        );
        let lifecycle = DeploymentLifecycle::new(
            instances.clone(),
            reports.clone(),
            metrics.clone(),
            shutdown.clone(),
            images,
        );
        let completion_clock: Arc<RwLock<accounting::CompletionClock>> =
            Arc::new(RwLock::new(Arc::new(mono_ns)));
        let completion = InvocationCompletion::new(
            instances.clone(),
            futures.clone(),
            wake,
            tasks.clone(),
            metrics.clone(),
            Duration::from_millis(cfg.cancellation_grace_ms),
            completion_clock.clone(),
        );
        let scheduler = SliceScheduler::new(
            &cfg,
            queue,
            instances.clone(),
            futures,
            completion.clone(),
            capacity,
            tasks.clone(),
        );
        let admission = admission::InvocationAdmission::new(
            &cfg,
            lifecycle.clone(),
            scheduler.clone(),
            metrics.clone(),
            tasks,
            completion_clock,
        );
        let executor = Arc::new_cyclic(|handle| ExecutionEngine {
            handle: handle.clone(),
            reports,
            admission,
            completion,
            instances,
            runtime: Some(runtime),
            scheduler,
            lifecycle,
            metrics,
            shutdown,
            cleanup,
            termination: tokio::sync::watch::channel(None).0,
        });

        Ok(executor)
    }

    /// Release one safe victim, allowing the host to resample before continuing.
    pub fn reclaim_step(&self) -> ReclaimProgress {
        self.instances.reclaim_step()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn reclamation_candidates(&self) -> Vec<reclamation::ReclaimSample> {
        self.instances.samples()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn reclaim_candidate(&self, candidate: reclamation::ReclaimSample) -> bool {
        self.instances.reclaim_sample(candidate)
    }

    pub fn counters(&self) -> ExecutionCounters {
        ExecutionCounters::new(&self.metrics)
    }

    pub fn metrics(&self) -> ExecutionSnapshot {
        self.metrics.snapshot()
    }

    /// Lets test fixtures inspect the recording machinery.
    #[cfg(any(test, feature = "test-util"))]
    pub fn metrics_raw(&self) -> &Arc<ExecutionMetrics> {
        &self.metrics
    }

    /// Warm instances waiting for a dispatch. An instance is Parked from the
    /// moment the guest returns but acquirable only once `finish_and_release`
    /// pools it, and the response leaves before that.
    #[cfg(any(test, feature = "test-util"))]
    pub fn idle_instances(&self, module: &Revision) -> Option<usize> {
        self.lifecycle
            .current(module)
            .map(|e| e.generation().idle())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn futures(&self) -> &Arc<PendingOperations> {
        self.completion.operations()
    }
    pub fn reactor(&self) -> &tokio::runtime::Handle {
        self.runtime
            .as_ref()
            .expect("runtime is taken only during drop")
            .handle()
    }
}

impl Drop for ExecutionEngine {
    fn drop(&mut self) {
        self.stop_on_drop();
        if let Some(rt) = self.runtime.take() {
            // The last executor reference can be released by an async callback.
            rt.shutdown_background();
        }
    }
}

/// Coarse wall clock in milliseconds. Guests never see it; they get the frozen
/// slice clock, so no timer is constructible in-guest.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Native monotonic nanoseconds, with no per-process origin subtracted.
/// `None` is a failed read; every
/// consumer subtracts on unsigned times, so a read flattened to zero would
/// produce a duration near 2^64 rather than a missing one.
pub fn mono_ns() -> Option<u64> {
    accounting::try_read_mono_ns()
}

/// Maximum simultaneous request dispatches sharing one instance.
pub(crate) const DEFAULT_REQUESTS_PER_INSTANCE: std::num::NonZeroU16 =
    std::num::NonZeroU16::new(8).expect("8 is positive");

#[async_trait::async_trait]
impl isoplane_contracts::lifecycle::ApplicationLifecycle for ExecutionEngine {
    async fn prepare(
        &self,
        revision: &Revision,
        runtime: &isoplane_contracts::identity::RuntimeVersion,
    ) -> Result<
        isoplane_contracts::lifecycle::PreparationReport,
        isoplane_contracts::lifecycle::PreparationFailure,
    > {
        self.lifecycle.prepare(revision, runtime).await
    }

    async fn register(
        &self,
        revision: &Revision,
        template: isoplane_contracts::lifecycle::TemplateReference,
        source: isoplane_contracts::lifecycle::RegistrationSource,
    ) -> Result<
        isoplane_contracts::lifecycle::RevisionRegistration,
        isoplane_contracts::lifecycle::LifecycleError,
    > {
        self.lifecycle.register(revision, template, source).await
    }

    async fn drain(
        &self,
        generation: &isoplane_contracts::identity::RegistrationId,
        deadline: Instant,
    ) -> Result<
        isoplane_contracts::lifecycle::DrainReport,
        isoplane_contracts::lifecycle::LifecycleError,
    > {
        self.lifecycle.drain(generation, deadline).await
    }

    async fn check_ready(
        &self,
        generation: &isoplane_contracts::identity::RegistrationId,
        deadline: Instant,
    ) -> Result<(), isoplane_contracts::lifecycle::LifecycleError> {
        self.lifecycle.check_ready(generation, deadline).await
    }
}

#[async_trait::async_trait]
impl isoplane_contracts::dispatch::InvocationDispatcher for ExecutionEngine {
    async fn dispatch(
        &self,
        target: isoplane_contracts::identity::InvocationTarget,
        work: isoplane_contracts::dispatch::Invocation,
        deadline: isoplane_contracts::dispatch::MatchDeadline,
        cancel: isoplane_contracts::dispatch::Cancellation,
    ) -> Result<isoplane_contracts::dispatch::Accepted, isoplane_contracts::dispatch::Refusal> {
        let revision = Revision::new(target.app(), target.version());
        let registration = target.registration();
        let invocation = work.id;
        let accepted = self
            .admission
            .admit(target.into_local(), work, deadline, cancel)
            .await;
        self.reports.publish(
            registration,
            revision,
            isoplane_contracts::observation::ExecutionPhase::Admission {
                invocation,
                decision: accepted.as_ref().map(|_| ()).map_err(|reason| *reason),
            },
        );
        accepted
    }
}
