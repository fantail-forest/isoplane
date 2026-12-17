use crate::PrepareError;
use isoplane_sandbox::wasm_sandbox::{
    api::{
        remaining_budget, ApplicationInitialization, ApplicationSource, InitializationStep,
        InitializationTurn, PreparationId, PreparationOperations,
    },
    image::format::PreparedIdentity,
    WasmSandbox,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Explicit deployment configuration and capability limits supplied by preparation.
#[derive(Clone, Serialize, Deserialize)]
pub struct Initialization {
    /// Explicit outbound authority; absent contexts cannot create host I/O.
    pub network: Option<crate::InitializationNetwork>,
    /// Deployment-bound JSON settings, including secrets; never include in diagnostics.
    pub runtime_config: Vec<u8>,
    /// Total initialization occupancy budget.
    pub occupancy_ms: u32,
    /// Total initialization wall backstop, including asynchronous waits.
    pub wall_ms: u32,
    /// Maximum retained guest log bytes.
    pub log_bytes: usize,
}

impl Initialization {
    pub fn limits(&self) -> isoplane_contracts::capacity::InitializationLimits {
        isoplane_contracts::capacity::InitializationLimits {
            occupancy_ms: self.occupancy_ms,
            wall_ms: self.wall_ms,
            log_bytes: self.log_bytes,
        }
    }

    /// An initialization with the deployment's settings, no outbound
    /// authority and the local default budgets. Set a field to change one.
    pub fn new(runtime_config: Vec<u8>) -> Self {
        Self {
            network: None,
            runtime_config,
            occupancy_ms: crate::preinit::DEFAULT_INITIALIZATION_OCCUPANCY_MS,
            wall_ms: crate::preinit::DEFAULT_INITIALIZATION_WALL_MS,
            log_bytes: crate::preinit::DEFAULT_INITIALIZATION_LOG_BYTES,
        }
    }

    /// Identifies source, configuration and capability inputs for captured-state reuse.
    /// Fresh random draws and execution budgets are excluded from this input identity.
    pub fn digest(&self, input_hash: [u8; 32]) -> Result<[u8; 32], postcard::Error> {
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.initialization-input.v4\0");
        hash.update(&postcard::to_allocvec(&(
            input_hash,
            &self.runtime_config,
            &self.network,
        ))?);
        Ok(*hash.finalize().as_bytes())
    }
}

pub(crate) fn initialize(
    engine: &WasmSandbox,
    plan: &crate::BuildRequest,
    source: ApplicationSource,
    identity: PreparedIdentity,
    storage: &std::path::Path,
    compiled: bool,
) -> Result<crate::PreparedApplication, PrepareError> {
    let request = &plan.initialization;
    let limits = request.limits();
    let start = Instant::now();
    let application_files = &plan.application_files;
    let memory_limit = plan.guest_memory_bytes.unwrap_or(plan.memory_limit).get();
    let owner = PreparationId::issue()?;
    let settings = isoplane_providers::application_secret_source::GuestSettings::from_json(
        &request.runtime_config,
    )
    .map_err(|_| {
        PrepareError::InvalidRequest("deployment settings must be a bounded JSON object of strings")
    })?;
    remaining_budget(&limits, 0, Duration::ZERO)?;
    let occupancy_start_ns = preparation_occupancy()?;
    let reactor = request
        .network
        .as_ref()
        .map(|_| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        })
        .transpose()
        .map_err(PrepareError::Io)?;
    let io = match (&request.network, &reactor) {
        (Some(network), Some(reactor)) => {
            let _entered = reactor.enter();
            Some(Arc::new(network.start(reactor.handle().clone(), owner)?))
        }
        _ => None,
    };
    let mut store = engine.begin_initialization(
        ApplicationInitialization {
            source,
            identity,
            memory_limit,
            log_bytes: request.log_bytes,
            settings,
            files: application_files.clone(),
            io: io.clone().map(|ops| ops as Arc<dyn PreparationOperations>),
        },
        owner,
    )?;
    let started = Instant::now();
    let mut idle_ns = 0u64;
    let mut slices_ns = 0u64;
    let reactor_ns = || io.as_ref().map_or(0, |io| io.reactor_occupancy_ns());
    loop {
        let ready;
        let step = match store.turn()? {
            InitializationTurn::Runtime => InitializationStep::Runtime,
            InitializationTurn::Application => InitializationStep::Application,
            InitializationTurn::Collect => InitializationStep::Collect,
            InitializationTurn::Complete => break,
            InitializationTurn::Resume => {
                let (Some(io), Some(reactor)) = (&io, &reactor) else {
                    return Err(PrepareError::NoWake);
                };
                let remaining = Duration::from_millis(u64::from(request.wall_ms))
                    .checked_sub(started.elapsed())
                    .ok_or(PrepareError::Deadline)?;
                let start = preparation_occupancy()?;
                ready = reactor
                    .block_on(async { tokio::time::timeout(remaining, io.next_completion()).await })
                    .map_err(|_| PrepareError::Deadline)?
                    .ok_or(PrepareError::NoWake)?;
                idle_ns = idle_ns.saturating_add(preparation_occupancy()?.saturating_sub(start));
                InitializationStep::Resume {
                    owner,
                    operation: ready.future,
                    result: &ready.result,
                }
            }
        };
        let budget = remaining_budget(
            &limits,
            slices_ns.saturating_add(reactor_ns()),
            started.elapsed(),
        )?;
        let report = engine.initialize(&mut store, step, budget)?;
        slices_ns = slices_ns.saturating_add(report.occupancy_ns);
        remaining_budget(
            &limits,
            slices_ns.saturating_add(reactor_ns()),
            started.elapsed(),
        )?;
    }
    let captured = engine.capture(store, storage)?;
    let occupied = preparation_occupancy()?
        .saturating_sub(occupancy_start_ns)
        .saturating_sub(idle_ns)
        .saturating_add(reactor_ns());
    let (product, template) = captured.encode(start, occupied, compiled)?;
    Ok(crate::PreparedApplication { product, template })
}

fn preparation_occupancy() -> Result<u64, PrepareError> {
    isoplane_sandbox::wasm_sandbox::try_occupancy_nanos().ok_or(PrepareError::InvalidRequest(
        "preparation worker occupancy clock is unavailable",
    ))
}
