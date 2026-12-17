//! Admission and instrumentation of portable inputs before compilation.
pub(crate) mod compiler;
mod instrumentation;
pub(crate) mod profile;
use isoplane_contracts::config::{AppManifest, GuestMemoryBytes};
mod checks;
mod report;
mod scan;

use wasmparser::{Validator, WasmFeatures};

pub use report::{ValidationReport, Violation, ViolationCode};

use checks::{check_bombs, check_exports, check_globals, check_imports, check_memory};
use scan::scan;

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

/// One policy for offline compilation, installation and local sessions.
pub struct ModuleAdmission;

impl ModuleAdmission {
    /// Validates with operator-selected structural limits, a fallback memory
    /// allowance and an optional explicit declaration ceiling. Reports every
    /// violation, not the first: a tenant learns everything wrong with an
    /// artifact in one round trip.
    pub fn portable(
        wasm: &[u8],
        memory_limit: isoplane_contracts::config::GuestMemoryBytes,
        memory: Option<isoplane_contracts::config::GuestMemoryBytes>,
        limits: &isoplane_contracts::config::ValidationLimits,
    ) -> std::result::Result<ValidationReport, Vec<Violation>> {
        validate_for_execution(wasm, memory_limit, memory, false, limits)
    }

    /// Validates a local debugger artifact with operator-selected limits.
    #[cfg(feature = "local-debug")]
    pub fn debug(
        wasm: &[u8],
        memory_limit: isoplane_contracts::config::GuestMemoryBytes,
        memory: Option<isoplane_contracts::config::GuestMemoryBytes>,
        limits: &isoplane_contracts::config::ValidationLimits,
    ) -> std::result::Result<ValidationReport, Vec<Violation>> {
        validate_for_execution(wasm, memory_limit, memory, true, limits)
    }

    /// Validate a module that carries its whole application and enforce its
    /// compressed-size budget before preparation.
    #[cfg(feature = "rust-guests")]
    pub fn self_contained(
        manifest: &AppManifest,
        wasm: &[u8],
    ) -> Result<ValidationReport, AdmissionError> {
        let report = Self::portable(
            wasm,
            manifest.memory_limit(),
            manifest.guest_memory_bytes,
            &manifest.validation_limits,
        )
        .map_err(AdmissionError::Rejected)?;
        let compressed = zstd::encode_all(wasm, 19).map_err(AdmissionError::Compress)?;
        let size = compressed.len() as u64;
        let limit = manifest.effective_limits().module_bytes_compressed;
        if size > limit {
            return Err(AdmissionError::TooLarge { size, limit });
        }
        Ok(report)
    }

    /// Validate the host-selected shared runtime with the application's structural limits.
    /// Its declared memory may span wasm32; execution enforces each application's memory
    /// budget. The application package has its own size check, excluding this shared code.
    pub fn shared_runtime(
        manifest: &AppManifest,
        wasm: &[u8],
    ) -> Result<ValidationReport, AdmissionError> {
        Self::portable(
            wasm,
            manifest.memory_limit(),
            Some(GuestMemoryBytes::WASM32_MAX),
            &manifest.validation_limits,
        )
        .map_err(AdmissionError::Rejected)
    }

    /// Expose the portable mutable state that a captured store must restore.
    pub fn expose_state(wasm: &[u8]) -> anyhow::Result<Vec<u8>> {
        instrumentation::instrument(wasm)
    }
}

fn validate_for_execution(
    wasm: &[u8],
    memory_limit: isoplane_contracts::config::GuestMemoryBytes,
    memory: Option<isoplane_contracts::config::GuestMemoryBytes>,
    local_debug: bool,
    limits: &isoplane_contracts::config::ValidationLimits,
) -> std::result::Result<ValidationReport, Vec<Violation>> {
    validate_portable(wasm, memory_limit, memory, local_debug, limits)
        .map_err(|failure| failure.violations)
}

struct Refusal {
    malformed: bool,
    violations: Vec<Violation>,
}

fn validate_portable(
    wasm: &[u8],
    memory_limit: GuestMemoryBytes,
    memory: Option<GuestMemoryBytes>,
    local_debug: bool,
    limits: &isoplane_contracts::config::ValidationLimits,
) -> std::result::Result<ValidationReport, Refusal> {
    let mut invalid = false;
    let mut v = Vec::new();
    let mut report = ValidationReport::default();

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
            if scan.local_debug != local_debug {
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
            check_globals(&scan, &mut v);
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

    if v.is_empty() {
        Ok(report)
    } else {
        Err(Refusal {
            malformed: invalid,
            violations: v,
        })
    }
}

/// A component's layer field (bytes 6..8) is `01 00`; a core module's is
/// `00 00`.
fn is_component(wasm: &[u8]) -> bool {
    wasm.len() >= 8 && wasm[0..4] == [0x00, 0x61, 0x73, 0x6d] && wasm[6..8] == [0x01, 0x00]
}

use super::api::{AdmissionFault, AdmittedModule, ModuleInput, ModuleProfile, ModulePurpose};

impl Refusal {
    fn classify(self) -> AdmissionFault {
        use ViolationCode::*;
        let has = |test: fn(ViolationCode) -> bool| self.violations.iter().any(|v| test(v.code));
        let classify = if self.malformed {
            AdmissionFault::InvalidModule
        } else if has(|code| code == LocalDebugArtifact) {
            return AdmissionFault::Denied;
        } else if has(|code| {
            matches!(
                code,
                V1UndeclaredImport | V1MissingExport | V1SignatureMismatch
            )
        }) {
            AdmissionFault::Signature
        } else if has(|code| code == V4ResourceBomb) {
            AdmissionFault::Structure
        } else if has(|code| code == V2ForbiddenFeature) {
            AdmissionFault::Feature
        } else {
            AdmissionFault::Memory
        };
        classify(AdmissionError::Rejected(self.violations))
    }
}

impl super::WasmSandbox {
    /// Reject a mismatched mode or budget before compiling any native code.
    /// Each deployment admits the original module under its own limits even
    /// when the compiler will reuse an already verified artifact.
    pub fn admit_module(
        &self,
        input: ModuleInput,
        profile: &ModuleProfile,
    ) -> Result<AdmittedModule, AdmissionFault> {
        let debug = match profile.purpose {
            #[cfg(feature = "local-debug")]
            ModulePurpose::Debug => true,
            ModulePurpose::Baseline | ModulePurpose::Application => false,
        };
        let report = validate_portable(
            input.wasm(),
            profile.memory_limit,
            profile
                .runtime
                .declared_memory_ceiling(profile.guest_memory_bytes),
            debug,
            &profile.limits,
        )
        .map_err(Refusal::classify)?;
        if profile.guest_memory_bytes.is_some_and(|limit| {
            isoplane_contracts::config::memory_ceiling_bytes(limit.get())
                > self.inner.cfg.max_memory_bytes
        }) {
            return Err(AdmissionFault::Capacity);
        }
        if profile.purpose == ModulePurpose::Baseline
            && (!report.has_initialize()
                || !report
                    .optional_exports
                    .contains(&isoplane_contracts::guest::imports::exports::INITIALIZE_RUNTIME))
        {
            return Err(AdmissionFault::MissingStage);
        }
        let instrumented = if !debug && report.has_initialize() {
            Some(ModuleAdmission::expose_state(input.wasm()).map_err(AdmissionFault::State)?)
        } else {
            None
        };
        Ok(AdmittedModule {
            source: input,
            report,
            instrumented,
            #[cfg(feature = "local-debug")]
            debug: debug.then(|| super::api::debug::DebugAdmission::new(self, profile)),
        })
    }
}
