//! One disposable store per attempt. CPU grants move into the blocking
//! worker, never into a parked future. The memory lease travels with the store.
use super::TemplatePreparation;
use crate::execution_engine::{
    accounting::OccupancyInterval,
    operations::{
        preparation::{PreparationEvent, PreparationWaiter, ReactorUsage},
        PendingOperations, Ready,
    },
};
use isoplane_contracts::{
    capacity::{
        CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, InitializationLimits,
        ReservationPolicy, WorkClass,
    },
    config::memory_ceiling_bytes,
    identity::Revision,
};
use isoplane_providers::application_secret_source::GuestSettings;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use {
    isoplane_sandbox::wasm_sandbox::api::remaining_budget,
    isoplane_sandbox::wasm_sandbox::api::ApplicationInitialization,
    isoplane_sandbox::wasm_sandbox::api::CaptureError,
    isoplane_sandbox::wasm_sandbox::api::InitializationStep,
    isoplane_sandbox::wasm_sandbox::api::InitializationTurn,
    isoplane_sandbox::wasm_sandbox::api::PreparationId,
    isoplane_sandbox::wasm_sandbox::image::application::ApplicationCapture,
    isoplane_sandbox::wasm_sandbox::image::application::ApplicationPlan,
    isoplane_sandbox::wasm_sandbox::image::capture::Initializing,
    isoplane_sandbox::wasm_sandbox::image::capture::VerifiedCapture,
    isoplane_sandbox::wasm_sandbox::InstanceStore, isoplane_sandbox::wasm_sandbox::RemainingBudget,
    isoplane_sandbox::wasm_sandbox::WasmSandbox,
};

struct Initializer {
    store: InstanceStore<Initializing>,
    _memory: CapacityLease,
}

struct Attempt {
    sandbox: Arc<WasmSandbox>,
    capacity: Arc<dyn ExecutionCapacity>,
    revision: Revision,
    limits: InitializationLimits,
    cancelled: CancellationToken,
    owner: PreparationId,
    start: Instant,
    deadline: tokio::time::Instant,
    guest_ns: u64,
    worker_ns: u64,
    reactor_ns: u64,
    incomplete: bool,
}

fn check(token: &CancellationToken) -> Result<(), CaptureError> {
    if token.is_cancelled() {
        Err(CaptureError::Cancelled)
    } else {
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, CaptureError> + Send + 'static,
) -> Result<T, CaptureError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| CaptureError::State(error.into()))?
}

fn worker_ns(interval: OccupancyInterval) -> Result<u64, CaptureError> {
    interval
        .try_elapsed_ns()
        .ok_or(CaptureError::InvalidRequest(
            "preparation worker occupancy clock is unavailable",
        ))
}

pub(in crate::execution_engine) struct Initialized {
    capture: VerifiedCapture,
    start: Instant,
    occupied: u64,
    compiled: bool,
}

impl Initialized {
    pub(in crate::execution_engine) async fn encode(
        self,
    ) -> Result<ApplicationCapture, CaptureError> {
        blocking(move || {
            ApplicationCapture::encode(self.capture, self.start, self.occupied, self.compiled)
        })
        .await
    }
}

impl TemplatePreparation {
    pub(in crate::execution_engine) async fn initialize(
        capacity: Arc<dyn ExecutionCapacity>,
        revision: Revision,
        plan: ApplicationPlan,
        settings: GuestSettings,
        cancelled: CancellationToken,
    ) -> Result<Initialized, CaptureError> {
        check(&cancelled)?;
        let start = Instant::now();
        // A pinned baseline or a compiled whole module never waives admission.
        let (plan, source, identity, admission_ns) = blocking(move || {
            let interval = OccupancyInterval::start();
            let runtime = &plan.bundle.runtime;
            let admitted = plan
                .base
                .sandbox()
                .admit_module(runtime.module.clone(), &runtime.policy)
                .map_err(|error| CaptureError::Input(error.into()))?;
            let source = plan.bind(&admitted)?;
            let identity = plan.bundle.identity(&settings)?;
            Ok((plan, (source, settings), identity, worker_ns(interval)?))
        })
        .await?;
        check(&cancelled)?;
        let limits = plan.bundle.limits;
        remaining_budget(&limits, 0, Duration::ZERO)?;
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(u64::from(limits.wall_ms));
        let lifetime = isoplane_sandbox::wasm_sandbox::network::NetworkLifetime::initialization(
            cancelled.clone(),
            deadline,
        );
        let (owner, mut waiter) = Arc::new(PendingOperations::new(
            plan.bundle.network.as_ref().map_or(0, |n| n.buffered_bytes),
        ))
        .open_preparation(plan.bundle.network.as_ref(), lifetime)?;
        let mut attempt = Attempt {
            sandbox: plan.base.sandbox().clone(),
            capacity,
            revision,
            limits,
            cancelled,
            owner,
            start: Instant::now(),
            deadline,
            guest_ns: 0,
            worker_ns: admission_ns,
            reactor_ns: 0,
            incomplete: false,
        };
        let profile = &plan.bundle.runtime.policy;
        let input = ApplicationInitialization {
            source: source.0,
            settings: source.1,
            files: plan.bundle.files,
            identity,
            io: waiter.operations(),
            log_bytes: limits.log_bytes,
            memory_limit: profile
                .guest_memory_bytes
                .unwrap_or(profile.memory_limit)
                .get(),
        };
        let result = attempt.drive(input, &mut waiter, plan.storage).await;
        attempt.charge(waiter.close().await);
        tracing::debug!(
            event = "preparation_settled",
            guest_ns = attempt.guest_ns,
            reactor_ns = attempt.reactor_ns,
            complete = !attempt.incomplete,
            succeeded = result.is_ok(),
            "application initialization settled"
        );
        let capture = result?;
        check(&attempt.cancelled)?;
        attempt.check_occupancy()?;
        let occupied = attempt.worker_ns.saturating_add(attempt.reactor_ns);
        let compiled = plan.base.compiled();
        Ok(Initialized {
            capture,
            start,
            occupied,
            compiled,
        })
    }
}

impl Attempt {
    fn charge(&mut self, usage: ReactorUsage) {
        self.reactor_ns = self.reactor_ns.saturating_add(usage.occupied_ns);
        self.incomplete |= usage.incomplete;
    }

    fn check_occupancy(&self) -> Result<(), CaptureError> {
        if self.incomplete {
            return Err(CaptureError::InvalidRequest(
                "preparation reactor occupancy clock is unavailable",
            ));
        }
        remaining_budget(
            &self.limits,
            self.guest_ns.saturating_add(self.reactor_ns),
            Duration::ZERO,
        )
        .map(drop)
    }

    fn budget(&self) -> Result<RemainingBudget, CaptureError> {
        check(&self.cancelled)?;
        if tokio::time::Instant::now() >= self.deadline {
            return Err(CaptureError::Deadline);
        }
        self.check_occupancy()?;
        remaining_budget(
            &self.limits,
            self.guest_ns.saturating_add(self.reactor_ns),
            self.start.elapsed(),
        )
    }

    async fn grant(&self, request: CapacityRequest) -> Result<CapacityLease, CaptureError> {
        self.budget()?;
        let policy = ReservationPolicy::Wait(Some(self.deadline));
        tokio::select! {
            biased;
            ()=self.cancelled.cancelled() => Err(CaptureError::Cancelled),
            grant=tokio::time::timeout_at(self.deadline,self.capacity.reserve(request,policy)) => match grant {
                Ok(Ok(lease))=>{self.budget()?;Ok(lease)}
                Ok(Err(CapacityError::Expired))|Err(_)=> Err(CaptureError::Deadline),
                Ok(Err(error))=>Err(error.into()),
            }
        }
    }

    async fn resume(&mut self, waiter: &mut PreparationWaiter) -> Result<Ready, CaptureError> {
        let event = tokio::select! {
            biased;
            ()=self.cancelled.cancelled()=>return Err(CaptureError::Cancelled),
            event=waiter.next(self.deadline)=>event,
        };
        let (ready, usage) = match event {
            PreparationEvent::Ready(ready, usage) => (Ok(ready), usage),
            PreparationEvent::NoWake(usage) => (Err(CaptureError::NoWake), usage),
            PreparationEvent::Deadline(usage) => (Err(CaptureError::Deadline), usage),
        };
        self.charge(usage);
        self.budget()?;
        ready
    }

    async fn drive(
        &mut self,
        input: ApplicationInitialization,
        waiter: &mut PreparationWaiter,
        storage: std::path::PathBuf,
    ) -> Result<VerifiedCapture, CaptureError> {
        let memory = self
            .grant(CapacityRequest::Memory {
                revision: self.revision.clone(),
                instance: None,
                bytes: memory_ceiling_bytes(input.memory_limit),
            })
            .await?;
        let sandbox = self.sandbox.clone();
        let owner = self.owner;
        let token = self.cancelled.clone();
        let (mut current, ns) = blocking(move || {
            check(&token)?;
            let interval = OccupancyInterval::start();
            let store = sandbox.begin_initialization(input, owner)?;
            Ok((
                Initializer {
                    store,
                    _memory: memory,
                },
                worker_ns(interval)?,
            ))
        })
        .await?;
        self.worker_ns = self.worker_ns.saturating_add(ns);

        loop {
            self.charge(waiter.take_usage());
            self.budget()?;
            let turn = current.store.turn()?;
            if turn == InitializationTurn::Complete {
                break;
            }
            let ready = if turn == InitializationTurn::Resume {
                Some(self.resume(waiter).await?)
            } else {
                None
            };
            let grant = self
                .grant(CapacityRequest::WorkerTurn {
                    revision: self.revision.clone(),
                    work: WorkClass::Preparation,
                })
                .await?;
            self.charge(waiter.take_usage());
            let before = self.budget()?;
            let limits = self.limits;
            let start = self.start;
            let sandbox = self.sandbox.clone();
            let token = self.cancelled.clone();
            let (returned, report, ns) = blocking(move || {
                let _turn = grant;
                check(&token)?;
                let interval = OccupancyInterval::start();
                let step = match (turn, &ready) {
                    (InitializationTurn::Runtime, _) => InitializationStep::Runtime,
                    (InitializationTurn::Application, _) => InitializationStep::Application,
                    (InitializationTurn::Collect, _) => InitializationStep::Collect,
                    (InitializationTurn::Resume, Some(ready)) => InitializationStep::Resume {
                        owner,
                        operation: ready.future,
                        result: &ready.result,
                    },
                    _ => return Err(CaptureError::NoWake),
                };
                let budget = remaining_budget(&limits, before.spent_ns, start.elapsed())?;
                let report = sandbox.initialize(&mut current.store, step, budget)?;
                Ok((current, report, worker_ns(interval)?))
            })
            .await?;
            current = returned;
            self.worker_ns = self.worker_ns.saturating_add(ns);
            self.guest_ns = self.guest_ns.saturating_add(report.occupancy_ns);
        }
        let sandbox = self.sandbox.clone();
        let token = self.cancelled.clone();
        let (capture, ns) = blocking(move || {
            let Initializer { store, _memory } = current;
            check(&token)?;
            let interval = OccupancyInterval::start();
            let capture = sandbox.capture(store, &storage)?;
            Ok((capture, worker_ns(interval)?))
        })
        .await?;
        self.worker_ns = self.worker_ns.saturating_add(ns);
        Ok(capture)
    }
}
