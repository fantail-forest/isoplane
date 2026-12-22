//! Keep the parser's borrowed index spaces local to validation. Only the
//! checked export layout survives alongside the public report.
mod interface;
mod scan;

use super::report::{Diagnostics, ValidationReport, Violation, ViolationCode};
use super::{instrumentation, Inspection, Phase, Refusal, ENGINE_FEATURES};
use isoplane_contracts::config::{GuestMemoryBytes, ValidationLimits};
use scan::scan;
use std::collections::{BTreeMap, BTreeSet};
use wasmparser::{
    Export, ExternalKind, FuncType, Import, MemoryType, TypeRef, Validator, WasmFeatures,
};

/// A custom section's name and the size of its data.
#[derive(Default)]
struct CustomSection<'a> {
    name: &'a str,
    bytes: u64,
}

#[derive(Default)]
struct Scan<'a> {
    /// Function types by type index; `None` for non-function composite types.
    func_types: Vec<Option<FuncType>>,
    imports: Vec<Import<'a>>,
    memories: Vec<MemoryType>,
    exports: Vec<Export<'a>>,
    /// Type index of every function in index-space order, imports first, so
    /// an export named by index can be type-checked.
    func_type_of: Vec<u32>,
    /// Mutability of every global in index-space order, imports first.
    global_mutable: Vec<bool>,
    /// Global names from the `name` section, by global index.
    global_names: BTreeMap<u32, String>,
    imported_funcs: u32,
    defined_funcs: u32,
    /// Unvalidated table64 sizes can sum beyond u64; their count is bounded by input bytes.
    table_elements: u128,
    max_locals: u32,
    max_locals_fn: u32,
    custom_section_bytes: u64,
    largest_custom: CustomSection<'a>,
    type_count: u32,
    element_segments: u32,
    data_segments: u32,
    nested: bool,
    local_debug: bool,
    automatic_start: bool,
}

/// Capture uses module order for mutable globals, and export order for
/// tables. Stable sorting preserves aliases of the same global.
#[derive(Default, Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(in crate::wasm_sandbox) struct CaptureExports {
    globals: Vec<String>,
    tables: Vec<String>,
}

impl CaptureExports {
    pub(in crate::wasm_sandbox) fn globals(&self) -> impl ExactSizeIterator<Item = &str> {
        self.globals.iter().map(String::as_str)
    }

    pub(in crate::wasm_sandbox) fn tables(&self) -> impl ExactSizeIterator<Item = &str> {
        self.tables.iter().map(String::as_str)
    }
}

impl Scan<'_> {
    fn inspect(
        &self,
        memory_limit: GuestMemoryBytes,
        memory: Option<GuestMemoryBytes>,
        phase: Phase,
        limits: &ValidationLimits,
        v: &mut Diagnostics,
    ) -> Option<Inspection> {
        let mut report = ValidationReport::default();
        if self.local_debug != (phase == Phase::Debug) {
            v.push(Violation::about(ViolationCode::LocalDebugArtifact,
                isoplane_contracts::guest::LOCAL_DEBUG_SECTION,
                if self.local_debug {
                    "local debugger artifacts cannot be deployed or prepared; publish without local debugging"
                } else {
                    "local debugging requires an explicitly marked raw debug artifact"
                }));
        }

        interface::check_imports(self, v, limits);
        interface::check_exports(self, &mut report, v, limits);
        if self.automatic_start {
            v.push(Violation::new(
                ViolationCode::NonReplayable,
                "preparation requires an explicit isoplane_initialize export, not a start section",
            ));
        }
        if phase != Phase::Executable
            && self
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
            check_globals(self, v);
        }
        check_memory(
            self,
            memory.map_or(memory_limit.get(), GuestMemoryBytes::get),
            memory.is_some(),
            v,
        );
        check_bombs(self, v, limits);

        if !v.is_empty() {
            return None;
        }
        let exports = if final_code {
            self.capture_exports()
        } else {
            CaptureExports::default()
        };
        Some(Inspection { report, exports })
    }

    fn capture_exports(&self) -> CaptureExports {
        let mut globals = Vec::new();
        let mut tables = Vec::new();
        for export in &self.exports {
            match export.kind {
                ExternalKind::Global
                    if self.global_mutable.get(export.index as usize) == Some(&true) =>
                {
                    globals.push((export.index, export.name))
                }
                ExternalKind::Table => tables.push(export.name.to_owned()),
                _ => {}
            }
        }
        globals.sort_by_key(|&(index, _)| index);
        CaptureExports {
            globals: globals
                .into_iter()
                .map(|(_, name)| name.to_owned())
                .collect(),
            tables,
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl CaptureExports {
    /// Harness modules may intentionally omit entry points, memory budgets
    /// or initializer exports. Retain their actual captured state.
    pub(in crate::wasm_sandbox) fn fixture(wasm: &[u8]) -> anyhow::Result<Self> {
        let module = scan(wasm)?;
        for import in &module.imports {
            anyhow::ensure!(
                crate::wasm_sandbox::abi::DeclaredImport::lookup(import.module, import.name)
                    .is_some(),
                "V1: undeclared import {}::{}",
                import.module,
                import.name
            );
        }
        for memory in &module.memories {
            anyhow::ensure!(!memory.shared, "V2: shared memory is not permitted");
            anyhow::ensure!(
                !memory.memory64,
                "V3: 64-bit linear memory is not permitted"
            );
        }
        anyhow::ensure!(
            module.memories.len() == 1,
            "V3: exactly one linear memory is required, found {}",
            module.memories.len()
        );
        Ok(module.capture_exports())
    }
}

fn func_type_index(t: &TypeRef) -> Option<u32> {
    match t {
        TypeRef::Func(i) | TypeRef::FuncExact(i) => Some(*i),
        _ => None,
    }
}

pub(super) fn validate_portable(
    wasm: &[u8],
    memory_limit: GuestMemoryBytes,
    memory: Option<GuestMemoryBytes>,
    phase: Phase,
    limits: &ValidationLimits,
) -> Result<Inspection, Refusal> {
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

    let mut v = Diagnostics::default();
    let inspection = match scan(wasm) {
        Ok(module) => module.inspect(memory_limit, memory, phase, limits, &mut v),
        Err(e) => {
            v.push(Violation::new(
                ViolationCode::V2ForbiddenFeature,
                format!("binary is not a well-formed core module: {e}"),
            ));
            None
        }
    };

    // The structural scan runs first so a module that fails V2 still gets a
    // complete report; a second parse with every feature on tells "uses a
    // proposal the profile turns off" from "malformed".
    let mut malformed = false;
    if let Err(e) = Validator::new_with_features(ENGINE_FEATURES).validate_all(wasm) {
        malformed = Validator::new_with_features(WasmFeatures::all())
            .validate_all(wasm)
            .is_err();
        let detail = if malformed {
            format!("bytecode validation failed: {}", e.message())
        } else {
            format!(
                "requires a WebAssembly proposal disabled by the Isoplane engine profile (V2): {}",
                e.message()
            )
        };
        v.push(Violation::new(ViolationCode::V2ForbiddenFeature, detail));
    } else if let Some(inspection) = inspection {
        return Ok(inspection);
    }
    Err(Refusal {
        malformed,
        violations: v.into_violations(),
    })
}

/// A component's layer field (bytes 6..8) is `01 00`; a core module's is
/// `00 00`.
fn is_component(wasm: &[u8]) -> bool {
    wasm.len() >= 8 && wasm[0..4] == [0x00, 0x61, 0x73, 0x6d] && wasm[6..8] == [0x01, 0x00]
}

/// The host captures globals only through exports, both into a template after
/// initialization and from a hibernating instance, so an unexported mutable
/// global would lose its value in either while the memory beside it kept its own.
fn check_globals(s: &Scan<'_>, v: &mut Diagnostics) {
    let exported: BTreeSet<u32> = s
        .exports
        .iter()
        .filter(|export| export.kind == ExternalKind::Global)
        .map(|export| export.index)
        .collect();
    for (index, _) in (0u32..)
        .zip(&s.global_mutable)
        .filter(|(index, mutable)| **mutable && !exported.contains(index))
    {
        let global = match s.global_names.get(&index) {
            Some(name) => format!("global {index} (`{name}`)"),
            None => format!("global {index}"),
        };
        v.push(Violation::about(
            ViolationCode::V1MissingExport,
            global.clone(),
            format!(
                "mutable {global} is not exported; the host captures globals only through \
                 their exports, so neither a template nor a hibernated instance would keep \
                 this global's value"
            ),
        ));
    }
}

fn check_memory(s: &Scan<'_>, ceiling_bytes: u64, require_maximum: bool, v: &mut Diagnostics) {
    let ceiling_pages = ceiling_bytes / isoplane_contracts::guest::WASM_PAGE_SIZE as u64;
    let pages_per_mib = (1 << 20) / isoplane_contracts::guest::WASM_PAGE_SIZE as u64;

    if s.memories.len() != 1 {
        v.push(Violation::new(
            ViolationCode::V3MemoryShape,
            format!(
                "module declares {} linear memories; exactly one is permitted. \
                 One memory is what makes the template image, the CoW clone and the \
                 hibernation page-diff a single object rather than a set",
                s.memories.len()
            ),
        ));
    }

    for m in &s.memories {
        if m.shared {
            v.push(Violation::new(
                ViolationCode::V3MemoryShape,
                "linear memory is declared `shared` — threads and shared memory are off \
                 (V2/V3: no shared memory means no counting thread)",
            ));
        }
        if m.memory64 {
            v.push(Violation::new(
                ViolationCode::V3MemoryShape,
                "64-bit linear memory is outside the engine profile",
            ));
        }
        match m.maximum {
            None if require_maximum => v.push(Violation::new(
                ViolationCode::V3MemoryShape,
                "an explicit guest memory budget requires a declared WebAssembly memory maximum",
            )),
            Some(max_pages) if max_pages > ceiling_pages => v.memory_limit(Violation::new(
                ViolationCode::V3MemoryShape,
                format!(
                    "declared memory maximum {} pages ({} MiB) exceeds the configured \
                     ceiling of {} pages ({} MiB)",
                    max_pages,
                    max_pages / pages_per_mib,
                    ceiling_pages,
                    ceiling_bytes >> 20
                ),
            )),
            _ => {}
        }
        if m.initial > ceiling_pages {
            v.memory_limit(Violation::new(
                ViolationCode::V3MemoryShape,
                format!(
                    "declared memory minimum {} pages exceeds the configured ceiling of {} \
                     pages — the module could never be instantiated",
                    m.initial, ceiling_pages
                ),
            ));
        }
    }
}

fn check_bombs(s: &Scan<'_>, v: &mut Diagnostics, policy: &ValidationLimits) {
    let function_count = s.imported_funcs.saturating_add(s.defined_funcs);

    let mut bomb = |cond: bool, detail: String| {
        if cond {
            v.push(Violation::new(ViolationCode::V4ResourceBomb, detail));
        }
    };
    bomb(
        function_count > policy.max_functions,
        format!(
            "{} functions exceeds MAX_FUNCTIONS={} — AOT compile time is superlinear in \
             function count and compile bombs are a real attack",
            function_count, policy.max_functions
        ),
    );
    bomb(
        s.max_locals > policy.max_locals_per_function,
        format!(
            "function #{} declares {} locals, exceeding MAX_LOCALS_PER_FUNCTION={}",
            s.max_locals_fn, s.max_locals, policy.max_locals_per_function
        ),
    );
    bomb(
        s.table_elements > u128::from(policy.max_table_elements),
        format!(
            "table space of {} elements exceeds MAX_TABLE_ELEMENTS={}",
            s.table_elements, policy.max_table_elements
        ),
    );
    bomb(
        s.custom_section_bytes > policy.max_custom_section_bytes,
        format!(
            "{} bytes of custom sections exceeds MAX_CUSTOM_SECTION_BYTES={} (largest: `{}`, \
             {} bytes)",
            s.custom_section_bytes,
            policy.max_custom_section_bytes,
            s.largest_custom.name,
            s.largest_custom.bytes
        ),
    );
    bomb(
        s.type_count > policy.max_types,
        format!(
            "{} types exceeds MAX_TYPES={}",
            s.type_count, policy.max_types
        ),
    );
    bomb(
        s.element_segments > policy.max_element_segments,
        format!(
            "{} element segments exceeds MAX_ELEMENT_SEGMENTS={}",
            s.element_segments, policy.max_element_segments
        ),
    );
    bomb(
        s.data_segments > policy.max_data_segments,
        format!(
            "{} data segments exceeds MAX_DATA_SEGMENTS={}",
            s.data_segments, policy.max_data_segments
        ),
    );
}

#[cfg(test)]
mod tests {

    use crate::wasm_sandbox::admission::{
        ModuleAdmission, ValidationReport, Violation, ViolationCode,
    };

    fn validate(
        wasm: &[u8],
        memory_limit: isoplane_contracts::config::GuestMemoryBytes,
    ) -> Result<ValidationReport, Vec<Violation>> {
        ModuleAdmission::portable(wasm, memory_limit, None, &Default::default())
    }

    fn guest(globals: &str) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(module
  {globals}
  (memory (export "memory") 1 2)
  (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 0))
  (func (export "isoplane_handle") (param i32 i32) (result i64) (i64.const 1))
  (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 1)))"#
        ))
        .expect("the global fixture must assemble")
    }

    fn missing_global_exports(wasm: &[u8]) -> Vec<(ViolationCode, Option<String>)> {
        validate(
            wasm,
            isoplane_contracts::config::GuestMemoryBytes::default(),
        )
        .err()
        .unwrap_or_default()
        .into_iter()
        .filter(|v| {
            v.subject
                .as_deref()
                .is_some_and(|s| s.starts_with("global "))
        })
        .map(|v| (v.code, v.subject))
        .collect()
    }

    #[test]
    fn unvalidated_table_sizes_are_rejected_with_an_exact_aggregate() {
        for tables in [
            "(table i64 0 9223372036854775808 funcref) \
             (table i64 0 9223372036854775808 funcref)",
            "(table i64 9223372036854775808 funcref) \
             (table i64 9223372036854775808 funcref)",
        ] {
            let wasm = wat::parse_str(format!("(module {tables})"))
                .expect("the oversized table fixture must assemble");
            let violations = validate(
                &wasm,
                isoplane_contracts::config::GuestMemoryBytes::default(),
            )
            .expect_err("oversized table64 sizes must be rejected");
            assert_eq!(
                violations
                    .iter()
                    .filter(|v| v.code == ViolationCode::V4ResourceBomb)
                    .map(|v| v.detail.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    "table space of 18446744073709551616 elements exceeds MAX_TABLE_ELEMENTS=1000000"
                ],
                "the aggregate must include every table's maximum or initial size: {tables}",
            );
            assert!(
                violations
                    .iter()
                    .any(|v| v.code == ViolationCode::V2ForbiddenFeature),
                "the table64 fixture must also fail bytecode validation: {violations:?}"
            );
        }
    }

    #[test]
    fn an_unvalidated_memory_maximum_is_rejected_with_accurate_units() {
        let wasm = wat::parse_str("(module (memory i64 0 18446744073709551615))")
            .expect("the oversized memory fixture must assemble");
        let violations = validate(
            &wasm,
            isoplane_contracts::config::GuestMemoryBytes::new(128 << 20).unwrap(),
        )
        .expect_err("an oversized memory64 maximum must be rejected");
        assert_eq!(
            violations
                .iter()
                .filter(|v| v.code == ViolationCode::V3MemoryShape)
                .map(|v| v.detail.as_str())
                .collect::<Vec<_>>(),
            vec![
                "64-bit linear memory is outside the engine profile",
                "declared memory maximum 18446744073709551615 pages (1152921504606846975 MiB) \
                 exceeds the configured ceiling of 2048 pages (128 MiB)",
            ],
        );
        assert!(
            violations
                .iter()
                .any(|v| v.code == ViolationCode::V2ForbiddenFeature),
            "the malformed memory must also fail bytecode validation: {violations:?}"
        );
    }

    #[test]
    fn an_unexported_mutable_global_is_rejected_by_name() {
        let wasm = guest("(global $counter (mut i64) (i64.const 0))");
        let violations = validate(
            &wasm,
            isoplane_contracts::config::GuestMemoryBytes::default(),
        )
        .expect_err("an unexported mutable global must be rejected");
        assert_eq!(
            violations
                .iter()
                .map(|v| (v.code, v.subject.as_deref()))
                .collect::<Vec<_>>(),
            vec![(ViolationCode::V1MissingExport, Some("global 0 (`counter`)"))],
        );
        assert!(
            violations[0].detail.contains("only through their exports"),
            "the detail says why: {}",
            violations[0].detail
        );
    }

    #[test]
    fn an_exported_mutable_global_is_admitted() {
        let wasm = guest(r#"(global $counter (export "counter") (mut i64) (i64.const 0))"#);
        validate(
            &wasm,
            isoplane_contracts::config::GuestMemoryBytes::default(),
        )
        .expect("an exported mutable global is restorable");
    }

    #[test]
    fn an_unexported_immutable_global_is_admitted() {
        let wasm = guest("(global $limit i64 (i64.const 0))");
        validate(
            &wasm,
            isoplane_contracts::config::GuestMemoryBytes::default(),
        )
        .expect("an immutable global holds no state");
    }

    #[test]
    fn global_indices_count_imported_globals_first() {
        let wasm = guest(
            r#"(import "env" "base" (global i32))
  (global i32 (i32.const 0))
  (global (mut i32) (i32.const 0))"#,
        );
        assert_eq!(
            missing_global_exports(&wasm),
            vec![(ViolationCode::V1MissingExport, Some("global 2".to_string()))],
        );
    }
}
