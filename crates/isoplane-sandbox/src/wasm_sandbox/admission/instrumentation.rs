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
    let mut output = Module::new();
    let mut globals = Vec::new();
    let mut tables = 0;
    // In an admitted core module the global and table sections precede
    // exports. Only that section changes. Code and data stay byte-identical.
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        if let Payload::ExportSection(reader) = payload {
            let mut exports = wasm_encoder::ExportSection::new();
            for export in reader {
                let export = export?;
                exports.export(export.name, export_kind(export.kind)?, export.index);
            }
            for &index in &globals {
                exports.export(
                    &format!("{GLOBAL_PREFIX}{index}"),
                    ExportKind::Global,
                    index,
                );
            }
            for index in 0..tables {
                exports.export(&format!("{TABLE_PREFIX}{index}"), ExportKind::Table, index);
            }
            output.section(&exports);
            continue;
        }
        if let Some((id, range)) = payload.as_section() {
            output.section(&RawSection {
                id,
                data: &wasm[range],
            });
        }
        match payload {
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
                        globals.push(u32::try_from(index)?);
                    }
                }
            }
            Payload::TableSection(reader) => tables = reader.count(),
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
