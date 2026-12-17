use crate::PrepareError;
use isoplane_sandbox::wasm_sandbox::{
    api::{
        ApplicationInitialization, ApplicationSource, InitializationStep, InitializationTurn,
        PreparationId, PreparationOperations, RuntimeInitialization,
    },
    SliceBudget, WasmSandbox,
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

/// What initialization observed.
#[derive(Serialize, Deserialize)]
pub struct Initialized {
    /// Preparation occupancy across compilation, initialization and verification, excluding idle I/O waits.
    pub preparation_occupancy_ns: u64,
    /// Runtime capabilities initialization was answered.
    pub pal_calls: Vec<isoplane_sandbox::wasm_sandbox::ImportCount>,
    /// Bounded log output from initialization.
    pub logs: Vec<String>,
    /// Whether preparation compiled the submitted module rather than reusing the supplied cache's compilation.
    pub compiled: bool,
}

/// Which stages to run and how to capture the results. Only the
/// self-contained application path can require a fresh compilation.
pub(crate) enum CaptureMode<'a> {
    /// The module's whole initialization, as a layer.
    #[cfg(all(target_os = "linux", feature = "rust-guests"))]
    Layered {
        wasm: &'a [u8],
        cache: &'a isoplane_runtime_build::compilation_cache::CompilationCache,
        identity: isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    },
    /// Only the runtime's own initializer, as a baseline that applications
    /// are prepared over.
    RuntimeBaseline {
        code: &'a isoplane_runtime_build::compilation_cache::CodeLease,
        storage: &'a std::path::Path,
        identity: isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    },
    /// The application's initializer, run on an activation of `base`, as a
    /// layer over it.
    Over {
        base: isoplane_sandbox::wasm_sandbox::TemplateImage,
        storage: &'a std::path::Path,
        identity: isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    },
}

pub(crate) struct InitializationOutput {
    pub initialized: Initialized,
    /// Initialized native code and explicit state.
    pub prepared: isoplane_sandbox::wasm_sandbox::image::format::PreparedTemplate,
    /// The captured state loaded back, as it was verified against the
    /// initialized instance; absent for a module with no initializer.
    pub restored: Option<isoplane_sandbox::wasm_sandbox::TemplateImage>,
}

pub(crate) fn initialize(
    engine: &WasmSandbox,
    request: &Initialization,
    application_files: &isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    memory_limit_bytes: Option<u64>,
    capture: CaptureMode<'_>,
) -> Result<InitializationOutput, PrepareError> {
    let owner = PreparationId::issue()?;
    let settings = isoplane_providers::application_secret_source::GuestSettings::from_json(
        &request.runtime_config,
    )
    .map_err(|_| {
        PrepareError::InvalidRequest("deployment settings must be a bounded JSON object of strings")
    })?;
    let memory_limit = memory_limit_bytes.ok_or(PrepareError::InvalidRequest(
        "initialization requires a memory limit",
    ))?;
    if request.occupancy_ms == 0 || request.wall_ms == 0 {
        return Err(PrepareError::InvalidRequest(
            "initialization limits must be positive",
        ));
    }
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
    let bind = |source, identity| {
        engine.begin_initialization(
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
        )
    };
    let (mut store, storage, compiled) = match capture {
        CaptureMode::RuntimeBaseline {
            code,
            storage,
            identity,
        } => (
            engine.initialize_runtime(
                RuntimeInitialization {
                    code: code.template().clone(),
                    identity,
                    memory_limit,
                    log_bytes: request.log_bytes,
                },
                owner,
            )?,
            storage,
            code.compilation().compiled(),
        ),
        CaptureMode::Over {
            base,
            storage,
            identity,
        } => (
            bind(ApplicationSource::Baseline(base), identity)?,
            storage,
            false,
        ),
        #[cfg(all(target_os = "linux", feature = "rust-guests"))]
        CaptureMode::Layered {
            wasm,
            cache,
            identity,
        } => {
            let instrumented =
                isoplane_sandbox::wasm_sandbox::admission::ModuleAdmission::expose_state(wasm)
                    .map_err(PrepareError::State)?;
            let loaded = cache
                .load(engine, &instrumented)
                .map_err(PrepareError::State)?;
            (
                bind(ApplicationSource::Whole(loaded.template), identity)?,
                cache.directory(),
                loaded.compilation.compiled(),
            )
        }
    };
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
        let budget = initialization_budget(
            request,
            slices_ns.saturating_add(reactor_ns()),
            started.elapsed(),
        )?;
        let report = engine.initialize(&mut store, step, budget)?;
        slices_ns = slices_ns.saturating_add(report.occupancy_ns);
        initialization_budget(
            request,
            slices_ns.saturating_add(reactor_ns()),
            started.elapsed(),
        )?;
    }
    let captured = engine.capture(store, storage)?;
    Ok(InitializationOutput {
        prepared: captured.prepared,
        restored: Some(captured.restored),
        initialized: Initialized {
            pal_calls: captured.pal_calls,
            logs: captured.logs,
            compiled,
            preparation_occupancy_ns: preparation_occupancy()?
                .saturating_sub(occupancy_start_ns)
                .saturating_sub(idle_ns)
                .saturating_add(reactor_ns()),
        },
    })
}

fn preparation_occupancy() -> Result<u64, PrepareError> {
    isoplane_sandbox::wasm_sandbox::try_occupancy_nanos().ok_or(PrepareError::InvalidRequest(
        "preparation worker occupancy clock is unavailable",
    ))
}

fn initialization_budget(
    request: &Initialization,
    spent_ns: u64,
    elapsed: Duration,
) -> Result<SliceBudget, PrepareError> {
    let remaining = Duration::from_millis(u64::from(request.wall_ms))
        .checked_sub(elapsed)
        .filter(|remaining| !remaining.is_zero())
        .ok_or(PrepareError::Deadline)?;
    if spent_ns >= u64::from(request.occupancy_ms) * 1_000_000 {
        return Err(PrepareError::Budget { completion: None });
    }
    Ok(SliceBudget {
        occupancy_ms: request.occupancy_ms,
        slice_wall_ms_cap: u32::try_from(
            remaining
                .as_nanos()
                .div_ceil(Duration::from_millis(1).as_nanos()),
        )
        .unwrap_or(u32::MAX),
        spent_ns,
    })
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn request() -> Initialization {
        Initialization {
            network: None,
            runtime_config: b"{}".to_vec(),
            occupancy_ms: 50,
            wall_ms: 100,
            log_bytes: 0,
        }
    }

    #[test]
    fn a_wake_receives_only_the_remaining_initialization_budget() {
        let request = request();
        let initial = initialization_budget(&request, 0, Duration::ZERO).unwrap();
        let wake = initialization_budget(&request, 7_000_000, Duration::from_millis(75)).unwrap();
        assert_eq!(
            initial.slice_wall_ms_cap, 100,
            "the initial slice must not extend its deadline"
        );
        assert_eq!(
            wake.slice_wall_ms_cap, 25,
            "host waits must reduce the next wall budget"
        );
        assert_eq!(
            wake.spent_ns, 7_000_000,
            "Occupancy consumed before a wait must remain charged"
        );
        assert_eq!(
            wake.occupancy_ms, initial.occupancy_ms,
            "waking must retain the original total occupancy budget"
        );
    }

    #[test]
    fn completion_at_or_after_the_initialization_deadline_is_refused() {
        for elapsed in [Duration::from_millis(100), Duration::from_millis(101)] {
            assert!(
                matches!(
                    initialization_budget(&request(), 0, elapsed),
                    Err(PrepareError::Deadline)
                ),
                "a wake or final completion cannot extend the initialization deadline"
            );
        }
    }

    #[test]
    fn submillisecond_remainder_is_rounded_up_only_for_the_engine_slice() {
        let budget = initialization_budget(&request(), 0, Duration::from_micros(99_500)).unwrap();
        assert_eq!(
            budget.slice_wall_ms_cap, 1,
            "the engine must receive a positive cap for a fractional remaining millisecond"
        );
    }
}
