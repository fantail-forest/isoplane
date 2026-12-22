//! Admission and instrumentation of portable inputs before compilation.
mod admitted;
mod instrumentation;
use super::api::{AdmissionFault, ModuleInput, ModuleProfile, ModulePurpose};
pub use admitted::AdmittedModule;
use isoplane_contracts::config::{AppManifest, GuestMemoryBytes};
use isoplane_contracts::identity::RuntimeVersion;
use std::sync::Arc;
mod checks;
mod report;
mod scan;

use wasmparser::{Validator, WasmFeatures};

pub use report::{ValidationReport, Violation, ViolationCode};

use checks::{check_bombs, check_exports, check_globals, check_imports, check_memory};
use scan::scan;
pub(super) use scan::CaptureExports;

/// The private export layout is useful only for the exact compiler input.
/// Package screening returns just the public report.
struct Inspection {
    report: ValidationReport,
    exports: CaptureExports,
}

/// The WebAssembly proposals the platform speaks, enforced here as V2 and
/// configured into the engine from this one definition.
///
/// * `threads` / `shared_everything_threads` — V2. No threads means no shared
///   memory, no atomics, and therefore **no counting thread**: the measurement
///   primitive most Spectre-class attacks need is not merely discouraged, it
///   fails to validate.
/// * `relaxed_simd` — V2: use the SIMD subset without implementation-dependent
///   result choices.
/// * `exceptions` / `legacy_exceptions` — V2, beyond the profile.
/// * `stack_switching` — the ABI is callback-CPS, with no engine stack
///   suspension. Engine-suspended stacks are exactly the thing invariant 3
///   exists to forbid, so the proposal that reintroduces them is off at the
///   bytecode level.
/// * `tail_call` — off as a conservative reading; a tail call to an import
///   is still covered by V1.
/// * `multi_memory` / `memory64` — exactly one linear memory, 32-bit. V3 says
///   the same thing structurally; both are checked.
/// * `gc` / `gc_types` — the guest ships its own GC inside linear memory, so
///   engine GC types would be a second heap the platform cannot see.
///   Invariant 1 says all tenant state is visible in linear memory + globals +
///   tables; wasm-GC objects would break that. Turning `gc_types` off also
///   removes `externref`, which is the right answer for a different reason: no
///   host pointers ever enter guest memory, and every host resource in this
///   platform is an opaque `u32` handle instead.
/// * `component_model` — the world is lowered to a flat core-wasm ABI under
///   module `isoplane`.
pub const ENGINE_FEATURES: WasmFeatures = {
    let f = WasmFeatures::WASM2
        .union(WasmFeatures::EXTENDED_CONST)
        .union(WasmFeatures::MULTI_VALUE)
        .union(WasmFeatures::SIGN_EXTENSION)
        .union(WasmFeatures::SATURATING_FLOAT_TO_INT)
        .union(WasmFeatures::BULK_MEMORY)
        .union(WasmFeatures::REFERENCE_TYPES)
        .union(WasmFeatures::SIMD);
    f.difference(
        WasmFeatures::THREADS
            .union(WasmFeatures::SHARED_EVERYTHING_THREADS)
            .union(WasmFeatures::RELAXED_SIMD)
            .union(WasmFeatures::EXCEPTIONS)
            .union(WasmFeatures::LEGACY_EXCEPTIONS)
            .union(WasmFeatures::STACK_SWITCHING)
            .union(WasmFeatures::TAIL_CALL)
            .union(WasmFeatures::MULTI_MEMORY)
            .union(WasmFeatures::MEMORY64)
            .union(WasmFeatures::GC)
            .union(WasmFeatures::GC_TYPES)
            .union(WasmFeatures::CUSTOM_PAGE_SIZES)
            .union(WasmFeatures::MEMORY_CONTROL)
            .union(WasmFeatures::WIDE_ARITHMETIC)
            .union(WasmFeatures::COMPONENT_MODEL),
    )
};

/// Admission failed before initialization or native compilation.
#[derive(Debug, thiserror::Error)]
pub enum AdmissionError {
    /// The module violates the sandbox contract or its configured limits.
    #[error("validation rejected the module ({} violation(s)):\n{}", .0.len(),
            .0.iter().map(|v| format!("  - {v}")).collect::<Vec<_>>().join("\n"))]
    Rejected(Vec<Violation>),
    /// The compressed application exceeds its operator-supplied budget.
    #[cfg(feature = "rust-guests")]
    #[error("module is {size} bytes compressed, over the configured limit of {limit}")]
    TooLarge {
        /// Compressed module size in bytes.
        size: u64,
        /// Configured maximum compressed size in bytes.
        limit: u64,
    },
    /// Compression failed while measuring the module.
    #[cfg(feature = "rust-guests")]
    #[error("compressing the module: {0}")]
    Compress(#[source] std::io::Error),
}

/// One issuer per sandbox, including when two sandboxes have equal limits.
/// Admitted code needs no reference to the compiler, watchdog or store pool.
pub struct ModuleAdmission {
    memory_ceiling_bytes: u64,
}

#[cfg(any(test, feature = "test-util"))]
impl ModuleAdmission {
    /// Inspect an executable module with the production structural rules.
    pub fn portable(
        wasm: &[u8],
        memory_limit: isoplane_contracts::config::GuestMemoryBytes,
        memory: Option<isoplane_contracts::config::GuestMemoryBytes>,
        limits: &isoplane_contracts::config::ValidationLimits,
    ) -> std::result::Result<ValidationReport, Vec<Violation>> {
        validate_portable(wasm, memory_limit, memory, Phase::Executable, limits)
            .map(|it| it.report)
            .map_err(|failure| failure.violations)
    }

    /// Validates a local debugger artifact with operator-selected limits.
    #[cfg(feature = "local-debug")]
    pub fn debug(
        wasm: &[u8],
        memory_limit: isoplane_contracts::config::GuestMemoryBytes,
        memory: Option<isoplane_contracts::config::GuestMemoryBytes>,
        limits: &isoplane_contracts::config::ValidationLimits,
    ) -> std::result::Result<ValidationReport, Vec<Violation>> {
        validate_portable(wasm, memory_limit, memory, Phase::Debug, limits)
            .map(|it| it.report)
            .map_err(|failure| failure.violations)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The compiler can make private state visible for capture.
    Source,
    /// The final code must already expose every mutable global.
    Executable,
    Debug,
}

impl Phase {
    fn source(profile: &ModuleProfile) -> Option<Self> {
        if profile.runtime.shared_runtime_sdk_version().is_none()
            && (!cfg!(feature = "rust-guests") || profile.purpose != ModulePurpose::Application)
        {
            return None;
        }
        Some(match profile.purpose {
            #[cfg(feature = "local-debug")]
            ModulePurpose::Debug => Self::Debug,
            ModulePurpose::Baseline | ModulePurpose::Application => Self::Source,
        })
    }

    fn needs_instrumentation(self, report: &ValidationReport) -> bool {
        self == Self::Source && report.has_initialize()
    }
}

struct Refusal {
    malformed: bool,
    violations: Vec<Violation>,
}

fn validate_portable(
    wasm: &[u8],
    memory_limit: GuestMemoryBytes,
    memory: Option<GuestMemoryBytes>,
    phase: Phase,
    limits: &isoplane_contracts::config::ValidationLimits,
) -> std::result::Result<Inspection, Refusal> {
    let mut invalid = false;
    let mut v = report::Diagnostics::default();
    let mut report = ValidationReport::default();
    let mut exports = CaptureExports::default();

    // The header says component or module, and the rejection can say which.
    if is_component(wasm) {
        return Err(Refusal {
            malformed: true,
            violations: vec![Violation::new(
            ViolationCode::V1UndeclaredImport,
            "artifact is a WebAssembly component; this platform lowers isoplane:platform@1 to a \
             flat core-wasm ABI under module `isoplane` and links no component imports",
        )],
        });
    }

    match scan(wasm) {
        Ok(scan) => {
            if scan.local_debug != (phase == Phase::Debug) {
                v.push(Violation::about(ViolationCode::LocalDebugArtifact,
                    isoplane_contracts::guest::LOCAL_DEBUG_SECTION,
                    if scan.local_debug {
                        "local debugger artifacts cannot be deployed or prepared; publish without local debugging"
                    } else {
                        "local debugging requires an explicitly marked raw debug artifact"
                    }));
            }

            check_imports(&scan, &mut v, limits);
            check_exports(&scan, &mut report, &mut v, limits);
            if scan.automatic_start {
                v.push(Violation::new(ViolationCode::NonReplayable,
                    "preparation requires an explicit isoplane_initialize export, not a start section"));
            }
            if phase != Phase::Executable
                && scan
                    .exports
                    .iter()
                    .any(|e| instrumentation::reserved(e.name))
            {
                v.push(Violation::new(
                    ViolationCode::NonReplayable,
                    "module collides with reserved preparation exports",
                ));
            }
            let final_code = !phase.needs_instrumentation(&report);
            if final_code {
                check_globals(&scan, &mut v);
            }
            check_memory(
                &scan,
                memory.map_or(
                    memory_limit.get(),
                    isoplane_contracts::config::GuestMemoryBytes::get,
                ),
                memory.is_some(),
                &mut v,
            );
            check_bombs(&scan, &mut v, limits);
            if v.is_empty() && final_code {
                exports = scan.capture_exports();
            }
        }
        Err(e) => {
            v.push(Violation::new(
                ViolationCode::V2ForbiddenFeature,
                format!("binary is not a well-formed core module: {e}"),
            ));
        }
    }

    // The structural scan runs first so a module that fails V2 still gets a
    // complete report; a second parse with every feature on tells "uses a
    // proposal the profile turns off" from "malformed".
    if let Err(e) = Validator::new_with_features(ENGINE_FEATURES).validate_all(wasm) {
        let malformed = Validator::new_with_features(WasmFeatures::all())
            .validate_all(wasm)
            .is_err();
        invalid = malformed;
        let detail = if malformed {
            format!("bytecode validation failed: {}", e.message())
        } else {
            format!(
                "requires a WebAssembly proposal disabled by the Isoplane engine profile (V2): {}",
                e.message()
            )
        };
        v.push(Violation::new(ViolationCode::V2ForbiddenFeature, detail));
    }

    let violations = v.into_violations();
    if violations.is_empty() {
        Ok(Inspection { report, exports })
    } else {
        Err(Refusal {
            malformed: invalid,
            violations,
        })
    }
}

/// A component's layer field (bytes 6..8) is `01 00`; a core module's is
/// `00 00`.
fn is_component(wasm: &[u8]) -> bool {
    wasm.len() >= 8 && wasm[0..4] == [0x00, 0x61, 0x73, 0x6d] && wasm[6..8] == [0x01, 0x00]
}

impl Refusal {
    fn classify(self) -> AdmissionFault {
        use ViolationCode::*;
        let classify = match self.violations.first().map(|issue| issue.code) {
            Some(LocalDebugArtifact) => return AdmissionFault::Denied,
            _ if self.malformed => AdmissionFault::InvalidModule,
            Some(NonReplayable) => {
                return AdmissionFault::State(AdmissionError::Rejected(self.violations).into())
            }
            Some(V2ForbiddenFeature) => AdmissionFault::Feature,
            Some(V3MemoryShape) => AdmissionFault::Memory,
            Some(V1UndeclaredImport | V1MissingExport | V1SignatureMismatch) => {
                AdmissionFault::Signature
            }
            Some(V4ResourceBomb) => AdmissionFault::Structure,
            None => AdmissionFault::InvalidModule,
        };
        classify(AdmissionError::Rejected(self.violations))
    }
}

/// Apply the same declared memory and structural policy to the package,
/// the admitted source and the executable produced by instrumentation.
fn inspect(wasm: &[u8], profile: &ModuleProfile, phase: Phase) -> Result<Inspection, Refusal> {
    validate_portable(
        wasm,
        profile.memory_limit,
        profile
            .runtime
            .declared_memory_ceiling(profile.guest_memory_bytes),
        phase,
        &profile.limits,
    )
}

#[cfg(feature = "rust-guests")]
fn size_budget(input: &ModuleInput, profile: &ModuleProfile) -> Result<(), AdmissionError> {
    if profile.runtime.shared_runtime_sdk_version().is_some() {
        return Ok(());
    }
    let limit = profile
        .module_bytes_compressed
        .unwrap_or_else(|| isoplane_contracts::config::Limits::default().module_bytes_compressed);
    let size = input.compressed_size().map_err(AdmissionError::Compress)?;
    if size > limit {
        return Err(AdmissionError::TooLarge { size, limit });
    }
    Ok(())
}

impl ModuleAdmission {
    pub(super) fn new(memory_ceiling_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            memory_ceiling_bytes,
        })
    }

    pub(super) fn screen(
        input: &ModuleInput,
        runtime: &RuntimeVersion,
        manifest: &AppManifest,
    ) -> Result<ValidationReport, AdmissionError> {
        let profile =
            ModuleProfile::for_application(runtime.clone(), manifest, ModulePurpose::Application);
        let phase = Phase::source(&profile).ok_or_else(|| {
            AdmissionError::Rejected(vec![Violation::new(
                ViolationCode::V2ForbiddenFeature,
                "self-contained applications are disabled",
            )])
        })?;
        let inspection = inspect(input.wasm(), &profile, phase)
            .map_err(|failure| AdmissionError::Rejected(failure.violations))?;
        #[cfg(feature = "rust-guests")]
        size_budget(input, &profile)?;
        Ok(inspection.report)
    }

    pub(super) fn admit_module(
        self: &Arc<Self>,
        input: ModuleInput,
        profile: &ModuleProfile,
    ) -> Result<AdmittedModule, AdmissionFault> {
        let phase = Phase::source(profile).ok_or(AdmissionFault::Denied)?;
        let mut inspection = inspect(input.wasm(), profile, phase).map_err(Refusal::classify)?;
        if profile.guest_memory_bytes.is_some_and(|limit| {
            isoplane_contracts::config::memory_ceiling_bytes(limit.get())
                > self.memory_ceiling_bytes
        }) {
            return Err(AdmissionFault::Capacity);
        }
        if profile.purpose == ModulePurpose::Baseline
            && !inspection.report.supports_shared_initialization()
        {
            return Err(AdmissionFault::MissingStage);
        }
        #[cfg(feature = "rust-guests")]
        size_budget(&input, profile).map_err(AdmissionFault::Size)?;
        let instrumented = if phase.needs_instrumentation(&inspection.report) {
            let code = instrumentation::instrument(input.wasm()).map_err(AdmissionFault::State)?;
            inspection = inspect(&code, profile, Phase::Executable).map_err(Refusal::classify)?;
            Some(code)
        } else {
            None
        };
        Ok(AdmittedModule::issue(
            self,
            profile,
            input,
            inspection,
            instrumented,
        ))
    }
}
