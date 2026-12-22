use super::{func_type_index, Diagnostics, Scan, ValidationReport, Violation, ViolationCode};
use crate::wasm_sandbox::abi::DeclaredImport;
use isoplane_contracts::{
    config::ValidationLimits,
    guest::{
        exports,
        imports::{Sig, Ty},
        pal,
    },
};
use wasmparser::{ExternalKind, FuncType, Import, TypeRef, ValType};

pub(super) fn check_imports(s: &Scan<'_>, v: &mut Diagnostics, policy: &ValidationLimits) {
    if s.nested {
        v.push(Violation::new(
            ViolationCode::V1UndeclaredImport,
            "module contains a nested module/component section; the artifact is a single \
             core module and nested instantiation is a linking escape hatch (V1)",
        ));
    }
    if s.imports.len() as u32 > policy.max_imports {
        v.push(Violation::new(
            ViolationCode::V4ResourceBomb,
            format!(
                "{} imports exceeds MAX_IMPORTS={}",
                s.imports.len(),
                policy.max_imports
            ),
        ));
    }

    for Import {
        module,
        name: field,
        ty,
    } in &s.imports
    {
        let Some(import) = DeclaredImport::lookup(module, field) else {
            let detail = if pal::is_wasi(module) {
                format!("WASI import `{module}`.`{field}` is outside the {} declared PAL functions (V1)", pal::PAL_IMPORTS.len())
            } else {
                format!("import `{module}`.`{field}` is not in the isoplane:platform@1 capability table (V1)")
            };
            v.push(Violation::about(
                ViolationCode::V1UndeclaredImport,
                format!("{module}.{field}"),
                detail,
            ));
            continue;
        };

        let (_, _, want) = import.declaration();
        let detail = match func_type_index(ty) {
            None => format!("declared as {}, expected a function", kind_label(ty)),
            Some(idx) => match s.func_types.get(idx as usize) {
                Some(Some(got)) if sig_matches(&want, got) => continue,
                Some(Some(got)) => format!(
                    "has signature {}, expected {}",
                    render_sig(got),
                    render_want(&want)
                ),
                _ => format!("references non-function type {idx}"),
            },
        };
        let subject = match import {
            DeclaredImport::Service(def) => def.name.to_owned(),
            DeclaredImport::Native(def) => def.full_name(),
        };
        v.push(Violation::about(
            ViolationCode::V1SignatureMismatch,
            subject,
            format!("import `{module}`.`{field}` {detail}"),
        ));
    }
}

pub(super) fn check_exports(
    s: &Scan<'_>,
    report: &mut ValidationReport,
    v: &mut Diagnostics,
    policy: &ValidationLimits,
) {
    let required = exports::REQUIRED.iter().map(|&name| (name, false));
    let optional = exports::OPTIONAL.iter().map(|&name| (name, true));
    for (name, optional) in required.chain(optional) {
        let Some(export) = s.exports.iter().find(|export| export.name == name) else {
            if !optional {
                v.push(Violation::about(
                    ViolationCode::V1MissingExport,
                    name,
                    format!("required guest export `{name}` is missing — the host has no way to enter this module"),
                ));
            }
            continue;
        };
        let signature = exports::signature(name);
        let want_kind = if signature.is_some() {
            ExternalKind::Func
        } else {
            ExternalKind::Memory
        };
        if !kind_matches(export.kind, want_kind) {
            v.push(Violation::new(
                ViolationCode::V1MissingExport,
                format!(
                    "export `{name}` is a {:?}, expected {want_kind:?}",
                    export.kind
                ),
            ));
            continue;
        }
        let Some(want) = signature else { continue };
        match s
            .func_type_of
            .get(export.index as usize)
            .and_then(|t| s.func_types.get(*t as usize))
        {
            Some(Some(got)) if sig_matches(&want, got) => {
                if optional {
                    report.record_optional(name);
                }
            }
            Some(Some(got)) => v.push(Violation::about(
                ViolationCode::V1SignatureMismatch,
                name,
                format!(
                    "export `{name}` has signature {}, world declares {}",
                    render_sig(got),
                    render_want(&want)
                ),
            )),
            _ => v.push(Violation::new(
                ViolationCode::V1SignatureMismatch,
                format!("export `{name}` does not resolve to a function type"),
            )),
        }
    }
    if s.exports.len() as u32 > policy.max_exports {
        v.push(Violation::new(
            ViolationCode::V4ResourceBomb,
            format!(
                "{} exports exceeds MAX_EXPORTS={}",
                s.exports.len(),
                policy.max_exports
            ),
        ));
    }
}

fn kind_label(ty: &TypeRef) -> &'static str {
    match ty {
        TypeRef::Memory(_) => "a memory",
        TypeRef::Table(_) => "a table",
        TypeRef::Global(_) => "a global",
        TypeRef::Tag(_) => "a tag",
        TypeRef::Func(_) | TypeRef::FuncExact(_) => "a function",
    }
}

fn kind_matches(got: ExternalKind, want: ExternalKind) -> bool {
    got == want || (want == ExternalKind::Func && got == ExternalKind::FuncExact)
}

fn ty_matches(want: Ty, got: ValType) -> bool {
    matches!(
        (want, got),
        (Ty::I32, ValType::I32) | (Ty::I64, ValType::I64)
    )
}

fn sig_matches(want: &Sig, got: &FuncType) -> bool {
    let (params, results) = (got.params(), got.results());
    want.params.len() == params.len()
        && want.results.len() == results.len()
        && want
            .params
            .iter()
            .zip(params)
            .all(|(a, b)| ty_matches(*a, *b))
        && want
            .results
            .iter()
            .zip(results)
            .all(|(a, b)| ty_matches(*a, *b))
}

fn render_sig(signature: &FuncType) -> String {
    let f = |v: &[ValType]| {
        v.iter()
            .map(|t| match t {
                ValType::I32 => "i32",
                ValType::I64 => "i64",
                ValType::F32 => "f32",
                ValType::F64 => "f64",
                ValType::V128 => "v128",
                ValType::Ref(_) => "ref",
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "({}) -> ({})",
        f(signature.params()),
        f(signature.results())
    )
}

fn render_want(sig: &Sig) -> String {
    let f = |v: &[Ty]| {
        v.iter()
            .map(|t| match t {
                Ty::I32 => "i32",
                Ty::I64 => "i64",
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("({}) -> ({})", f(sig.params), f(sig.results))
}
