use anyhow::{bail, ensure};
use wasm_encoder::{ExportKind, Module, RawSection};
use wasmparser::{ExternalKind, Parser, Payload, ValType};

const GLOBAL_PREFIX: &str = "isoplane.prepare.global.";
const TABLE_PREFIX: &str = "isoplane.prepare.table.";

pub(super) fn reserved(name: &str) -> bool {
    name.starts_with(GLOBAL_PREFIX) || name.starts_with(TABLE_PREFIX)
}

/// Expose every mutable global and table in a checked initializer. Reject
/// state a template cannot carry before offering the module to a compiler.
pub(super) fn instrument(wasm: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut globals = Vec::new();
    let mut tables = 0;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::GlobalSection(reader) => {
                for (index, global) in reader.into_iter().enumerate() {
                    let global = global?;
                    if global.ty.mutable {
                        ensure!(
                            matches!(
                                global.ty.content_type,
                                ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64
                            ),
                            "mutable global {index} has an unsupported capture type"
                        );
                        globals.push((u32::try_from(index)?, format!("{GLOBAL_PREFIX}{index}")));
                    }
                }
            }
            Payload::TableSection(reader) => tables = reader.count(),
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    ensure!(
                        matches!(import?.ty, wasmparser::TypeRef::Func(_)),
                        "preparation admits function imports only"
                    );
                }
            }
            Payload::CodeSectionEntry(body) => {
                let mut reader = body.get_operators_reader()?;
                while !reader.eof() {
                    use wasmparser::Operator;
                    match reader.read()? {
                        Operator::TableSet { .. }
                        | Operator::TableGrow { .. }
                        | Operator::TableFill { .. }
                        | Operator::TableCopy { .. }
                        | Operator::TableInit { .. }
                        | Operator::ElemDrop { .. }
                        | Operator::DataDrop { .. } => bail!(
                            "preparation cannot preserve mutable table or passive segment state"
                        ),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let mut output = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        if let Payload::ExportSection(reader) = payload {
            let mut exports = wasm_encoder::ExportSection::new();
            for export in reader {
                let export = export?;
                ensure!(
                    !reserved(export.name),
                    "module collides with reserved preparation exports"
                );
                exports.export(export.name, export_kind(export.kind)?, export.index);
            }
            for (index, name) in &globals {
                exports.export(name, ExportKind::Global, *index);
            }
            for index in 0..tables {
                exports.export(&format!("{TABLE_PREFIX}{index}"), ExportKind::Table, index);
            }
            output.section(&exports);
        } else if let Some((id, range)) = payload.as_section() {
            output.section(&RawSection {
                id,
                data: &wasm[range],
            });
        }
    }
    Ok(output.finish())
}

fn export_kind(kind: ExternalKind) -> anyhow::Result<ExportKind> {
    Ok(match kind {
        ExternalKind::Func | ExternalKind::FuncExact => ExportKind::Func,
        ExternalKind::Table => ExportKind::Table,
        ExternalKind::Memory => ExportKind::Memory,
        ExternalKind::Global => ExportKind::Global,
        ExternalKind::Tag => bail!("exception tags are not supported in prepared applications"),
    })
}
