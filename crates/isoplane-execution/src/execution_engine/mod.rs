//! Invocation admission, guest scheduling and deployment lifecycle for one host.
//!
//! Only an accepted invocation can reach the live scheduler. Admission and
//! delivery use separate ownership from terminal execution. Registration
//! identity stays pinned through placement, completion and reclamation.
use std::{
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};

use accounting::statistics::ExecutionMetrics;
pub use accounting::statistics::{ExecutionCounters, ExecutionSnapshot};
use isoplane_sandbox::wasm_sandbox::OperationServices;
use operations::PendingOperations;
use operations::ServingOperations;
pub use route_breaker::RouteBreakerConfig;

mod accounting;
mod admission;
mod background;
mod completion;
mod first_activation;
#[cfg(test)]
mod fixtures;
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
use isoplane_sandbox::wasm_sandbox::{DebugCapability, DebugModule, DEBUG_BUDGET_MS};
#[cfg(feature = "local-debug")]
pub use lifecycle::DebugRegistration;
pub use reclamation::ReclaimProgress;

use completion::InvocationCompletion;
use instances::InstanceManager;
use isoplane_contracts::identity::Revision;
use lifecycle::{DeploymentLifecycle, EngineSource};
use scheduling::SliceScheduler;
pub use state::artifacts::{ServingArtifacts, ServingImage};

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
        plan: isoplane_sandbox::wasm_sandbox::ApplicationPlan,
        settings: isoplane_providers::application_secret_source::GuestSettings,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::ApplicationCapture,
        isoplane_sandbox::wasm_sandbox::CaptureError,
    > {
        let authority = super::instances::test_capacity::TestCapacity::for_host(
            &super::ExecutionConfig::default(),
        );
        super::preparation::TemplatePreparation::initialize(
            authority,
            &isoplane_sandbox::wasm_sandbox::NetworkAuthority::system,
            super::Revision::new("fixture", "private"),
            plan,
            settings,
            cancel,
        )
        .await?
        .encode()
        .await
    }

    pub use super::accounting::{wall_millis, ApplicationUsage, OccupancyInterval};
    pub use super::admission::fixtures::RequestRoute;
    pub use super::completion::InvocationReply;
    pub use super::operations::ServingOperations;
    pub use super::operations::{
        PendingOperations, Ready, WakeTarget, INSTANCE_WORK, INVALID_FUTURE,
    };
    pub use super::reclamation::{ReclaimKind, ReclaimSample};
    #[cfg(feature = "test-util")]
    pub use super::scheduling::with_requested_handoff;
    pub use super::state::scope::{InstanceExecution, LivePlatform};
    pub use super::state::ReadySignal;
    pub use super::state::{BackgroundTurn, ReadyWork, ScheduleResult};
}

#[derive(Debug, Clone)]
/// Per-host limits, scheduling policy and operating budgets.
pub struct ExecutionConfig {
    /// Label used in worker names and diagnostic events.
    pub name: String,
    /// Maximum live instances for each application across its versions.
    pub instances_per_application: u32,
    /// Maximum concurrent HTTP request dispatches sharing one guest instance.
    pub requests_per_instance: std::num::NonZeroU16,
    /// Worker count and upper bound on concurrent guest turns.
    pub exec_threads: usize,
    /// Async workers serving guest I/O and wake sources.
    pub reactor_threads: usize,
    /// Queued dispatch capacity contributed by each execution thread to the shared backlog.
    pub queue_depth_per_worker: usize,
    /// Largest warm pool retained for each registered generation.
    pub max_idle_per_generation: usize,
    /// Per-instance byte cap for undelivered future payloads and read reservations.
    /// Reads wait for capacity; zero refuses nonempty results. Transport buffers
    /// and the guest heap are excluded.
    pub buffered_future_bytes: usize,
    /// High-water mark for queued HTTP response bytes; writes wait for readers.
    /// This does not limit the total size of a response.
    pub response_queue_bytes: usize,
    /// Elapsed-time backstop for one slice, independent of occupancy.
    pub slice_wall_ms_cap: u32,
    /// How long a dispatch has to finish once its cancellation is requested,
    /// by its CPU budget or its client going away, before the host kills it,
    /// evicting its instance and failing every dispatch on it.
    pub cancellation_grace_ms: u64,
    /// Host resources retained on behalf of each guest instance.
    pub guest_resources: isoplane_sandbox::wasm_sandbox::GuestResourceLimits,
    /// Per-route failure policy applied at invocation admission.
    pub breaker: RouteBreakerConfig,
    /// Period between passes over idle residents.
    pub sweep_interval_ms: u64,
    /// Stop a resident this long after the final active request finishes,
    /// including residents with no timers or other retained work.
    pub background_idle_limit_ms: u64,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            name: "isoplane".into(),
            instances_per_application: 16,
            requests_per_instance: crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            // The host sizes its own listener, reactor and guest pools.
            exec_threads: 1,
            reactor_threads: 1,
            queue_depth_per_worker: 64,
            max_idle_per_generation: 64,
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

/// A host setting prevented construction of a worker pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidExecutionConfig {
    /// No worker can take a guest turn.
    #[error("exec_threads must be positive")]
    Workers,
    /// No asynchronous worker can drive operations.
    #[error("reactor_threads must be positive")]
    Reactor,
    /// Each execution worker must contribute at least one backlog place.
    #[error("queue_depth_per_worker must be positive")]
    QueueDepth,
    /// The resulting backlog exceeds the supported semaphore size.
    #[error("queue_depth_per_worker times exec_threads exceeds the scheduler capacity")]
    QueueCapacity,
    /// The interval between idle sweeps must be positive.
    #[error("sweep_interval_ms must be positive")]
    Maintenance,
    /// A resident needs a positive idle allowance.
    #[error("background_idle_limit_ms must be positive")]
    BackgroundIdle,
    /// A cancelled dispatch needs a positive grace period.
    #[error("cancellation_grace_ms must be positive")]
    Grace,
    /// A streaming response requires space for at least one byte.
    #[error("response_queue_bytes must be positive")]
    ResponseQueue,
}

/// The engine failed to start and cannot accept work.
#[derive(Debug, thiserror::Error)]
pub enum EngineStartError {
    /// Check host settings before trying again.
    #[error(transparent)]
    Configuration(#[from] InvalidExecutionConfig),
    /// Failed to start the operation runtime.
    #[error("starting execution reactor: {0}")]
    Reactor(#[source] std::io::Error),
    /// Failed to start all guest scheduling workers.
    #[error("starting guest workers: {0}")]
    Workers(#[source] std::io::Error),
    /// Failed to start the resident maintenance loop.
    #[error("starting instance maintenance: {0}")]
    Maintenance(#[source] std::io::Error),
}

impl ExecutionConfig {
    fn admission(&self) -> admission::AdmissionPolicy {
        admission::AdmissionPolicy {
            breaker: self.breaker,
            slice_wall_ms_cap: self.slice_wall_ms_cap,
            response_queue_bytes: self.response_queue_bytes,
        }
    }

    fn placement(&self) -> instances::PlacementPolicy {
        instances::PlacementPolicy {
            name: self.name.clone(),
            instances_per_application: self.instances_per_application,
            requests_per_instance: self.requests_per_instance,
            max_idle_per_generation: self.max_idle_per_generation,
            guest_resources: self.guest_resources,
            idle_limit: Duration::from_millis(self.background_idle_limit_ms),
        }
    }

    fn scheduling(&self) -> Result<scheduling::SchedulerPlan<'_>, InvalidExecutionConfig> {
        if self.response_queue_bytes == 0 {
            return Err(InvalidExecutionConfig::ResponseQueue);
        }
        scheduling::SchedulerPlan::new(
            &self.name,
            self.exec_threads,
            self.queue_depth_per_worker,
            self.slice_wall_ms_cap,
        )
    }

    /// Validates settings for an executor driven by its own execution workers.
    pub fn validate(&self) -> Result<(), InvalidExecutionConfig> {
        self.worker_plan().map(|_| ())
    }

    fn worker_plan(&self) -> Result<scheduling::SchedulerPlan<'_>, InvalidExecutionConfig> {
        if self.exec_threads == 0 {
            return Err(InvalidExecutionConfig::Workers);
        }
        if self.reactor_threads == 0 {
            return Err(InvalidExecutionConfig::Reactor);
        }
        let plan = self.scheduling()?;
        if self.sweep_interval_ms == 0 {
            return Err(InvalidExecutionConfig::Maintenance);
        }
        if self.background_idle_limit_ms == 0 {
            return Err(InvalidExecutionConfig::BackgroundIdle);
        }
        if self.cancellation_grace_ms == 0 {
            return Err(InvalidExecutionConfig::Grace);
        }
        Ok(plan)
    }
}

/// Owns the lifetime of registered application revisions and accepted work.
/// Callers submit invocations through [`isoplane_contracts::dispatch::InvocationDispatcher`].
pub struct ExecutionEngine {
    reactor: state::tasks::Reactor,
    scheduler: Arc<SliceScheduler>,
    instances: Arc<InstanceManager>,
    lifecycle: Arc<DeploymentLifecycle>,
    admission: admission::InvocationAdmission,
    metrics: Arc<ExecutionMetrics>,
    shutdown: Arc<AtomicBool>,
    termination: tokio::sync::watch::Sender<Option<ShutdownStatus>>,
}

impl ExecutionEngine {
    /// Authorize production of private application images. This grants
    /// no dispatch, registration, selection or retirement authority.
    /// Stopping the producer cancels private work. A write that has
    /// begun returns its own result even during shutdown.
    pub fn producer(
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        images: Arc<PreparationArtifacts>,
        connections: Arc<isoplane_sandbox::wasm_sandbox::PreparationConnections>,
        stop: &tokio_util::sync::CancellationToken,
    ) -> PreparationAccess {
        PreparationAccess::new(capacity, images, connections, stop)
    }

    /// Start the host's scheduling pool against its shared resource authority.
    pub fn start(
        cfg: ExecutionConfig,
        services: Arc<OperationServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        observer: Arc<dyn isoplane_contracts::observation::ExecutionObserver>,
        images: Arc<ServingArtifacts>,
    ) -> Result<Arc<Self>, EngineStartError> {
        Self::launch(
            cfg,
            services,
            capacity,
            accounting::ExecutionReports::new(observer),
            EngineSource::Registered(images),
        )
    }

    /// A debugger owns a dedicated pool with no installation or artifact
    /// reader. The backstop is chosen here and never changes a running pool.
    #[cfg(feature = "local-debug")]
    pub fn start_debug(
        mut cfg: ExecutionConfig,
        services: Arc<OperationServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        observer: Arc<dyn isoplane_contracts::observation::ExecutionObserver>,
    ) -> Result<Arc<Self>, EngineStartError> {
        cfg.slice_wall_ms_cap = DEBUG_BUDGET_MS;
        Self::launch(
            cfg,
            services,
            capacity,
            accounting::ExecutionReports::new(observer),
            EngineSource::Debug,
        )
    }

    /// Consume a session capability and register one module on its dedicated debug engine.
    /// Dropping the returned guard ends the session.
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
        services: Arc<OperationServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        reports: accounting::ExecutionReports,
        source: EngineSource,
    ) -> Result<Arc<Self>, EngineStartError> {
        let sweep =
            (!source.debug_only()).then(|| Duration::from_millis(cfg.sweep_interval_ms.max(1)));
        let executor = Self::assemble(cfg, services, capacity, reports, source)?;
        executor
            .scheduler
            .start_workers()
            .map_err(EngineStartError::Workers)?;
        if let Some(interval) = sweep {
            executor
                .instances
                .start_maintenance(interval)
                .map_err(EngineStartError::Maintenance)?;
        }
        Ok(executor)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn new(
        cfg: ExecutionConfig,
        services: Arc<OperationServices>,
    ) -> Result<Arc<Self>, EngineStartError> {
        let capacity = instances::test_capacity::TestCapacity::for_host(&cfg);
        Self::launch(
            cfg,
            services,
            capacity,
            accounting::ExecutionReports::default(),
            EngineSource::Isolated,
        )
    }

    #[cfg(test)]
    fn build(
        cfg: ExecutionConfig,
        services: Arc<OperationServices>,
    ) -> Result<Arc<Self>, EngineStartError> {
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
        services: Arc<OperationServices>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        reports: accounting::ExecutionReports,
        source: EngineSource,
    ) -> Result<Arc<Self>, EngineStartError> {
        #[cfg(test)]
        crate::test_events::install();
        let plan = match source {
            // Only isolated fixtures can drive scheduler turns without workers.
            #[cfg(any(test, feature = "test-util"))]
            EngineSource::Isolated => cfg.scheduling()?,
            _ => cfg.worker_plan()?,
        };
        let reactor = state::tasks::Reactor::start(cfg.reactor_threads, &cfg.name)
            .map_err(EngineStartError::Reactor)?;

        let metrics = Arc::new(ExecutionMetrics::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let operations = Arc::new(PendingOperations::new(cfg.buffered_future_bytes));
        let placement =
            InstanceManager::configure(cfg.placement(), capacity.clone(), metrics.clone());
        let scheduling = SliceScheduler::configure(
            plan,
            capacity,
            operations.clone(),
            placement.lookup(),
            metrics.clone(),
        );
        let tasks = reactor.scope(scheduling.cancellation(), shutdown.clone());
        let runtime = Arc::new(ServingOperations::new(
            services,
            operations.clone(),
            scheduling.wake(),
            reactor.handle().clone(),
            metrics.clone(),
        ));
        let instances = placement.bind(runtime, tasks.clone(), scheduling.returns());
        let lifecycle = DeploymentLifecycle::new(
            instances.clone(),
            reports.clone(),
            metrics.clone(),
            scheduling.cancellation(),
            source,
        );
        let completion = InvocationCompletion::new(
            operations,
            scheduling.wake(),
            tasks.clone(),
            metrics.clone(),
            Duration::from_millis(cfg.cancellation_grace_ms),
        );
        let scheduler = scheduling.bind(instances.clone(), completion, tasks.clone());
        let admission = admission::InvocationAdmission::new(
            cfg.admission(),
            lifecycle.clone(),
            scheduler.clone(),
            metrics.clone(),
            tasks,
            reports,
        );
        Ok(Arc::new(Self {
            reactor,
            admission,
            instances,
            scheduler,
            lifecycle,
            metrics,
            shutdown,
            termination: tokio::sync::watch::channel(None).0,
        }))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn reclamation_candidates(&self) -> Vec<reclamation::ReclaimSample> {
        self.instances.samples()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn reclaim_candidate(&self, candidate: reclamation::ReclaimSample) -> bool {
        self.instances.reclaim_sample(candidate)
    }

    /// Share a read-only source of snapshots without retaining the engine.
    pub fn counters(&self) -> ExecutionCounters {
        ExecutionCounters::new(&self.metrics)
    }

    /// Take one sample of the execution counters and resident population.
    pub fn metrics(&self) -> ExecutionSnapshot {
        self.metrics.snapshot()
    }

    /// Warm instances waiting for a dispatch. An instance is Parked from the
    /// moment the guest returns but acquirable only once `finish_and_release`
    /// pools it, and the response leaves before that.
    #[cfg(any(test, feature = "test-util"))]
    pub fn idle_instances(&self, revision: &Revision) -> Option<usize> {
        self.lifecycle
            .current(revision)
            .map(|e| e.generation().idle())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn futures(&self) -> &Arc<PendingOperations> {
        self.scheduler.completion().operations()
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn reactor(&self) -> &tokio::runtime::Handle {
        self.reactor.handle()
    }
}

/// The pressure monitor can request a single release. Scheduling and selection
/// of the victim remain inside the engine.
pub trait PressureRelief: Send + Sync {
    /// Resample memory after a release before requesting another step.
    fn reclaim_step(&self) -> ReclaimProgress;
}

impl PressureRelief for ExecutionEngine {
    fn reclaim_step(&self) -> ReclaimProgress {
        self.instances.reclaim_step()
    }
}

impl Drop for ExecutionEngine {
    fn drop(&mut self) {
        self.stop_on_drop();
    }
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
        self.lifecycle.check_ready(generation, deadline)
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
        self.admission
            .admit(target.into_local()?, work, deadline, cancel)
            .await
    }
}
