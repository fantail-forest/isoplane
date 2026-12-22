use super::{func_type_index, CustomSection, Scan};
use std::collections::BTreeMap;
use wasmparser::{CompositeInnerType, KnownCustom, Name, Parser, Payload, TypeRef};

pub(super) fn scan(wasm: &[u8]) -> anyhow::Result<Scan<'_>> {
    let mut s = Scan::default();
    let mut code_entries = 0;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::Version { encoding, .. } => {
                if encoding != wasmparser::Encoding::Module {
                    anyhow::bail!("expected a core wasm module; got a component");
                }
            }
            Payload::TypeSection(r) => {
                for group in r {
                    for sub in group?.into_types() {
                        s.type_count += 1;
                        match sub.composite_type.inner {
                            CompositeInnerType::Func(ft) => s.func_types.push(Some(ft)),
                            _ => s.func_types.push(None),
                        }
                    }
                }
            }
            Payload::ImportSection(r) => {
                // The compact-import encodings are outside the profile, and
                // still scanned: an undeclared import must not hide behind an
                // encoding V2 rejects second.
                for imp in r.into_imports() {
                    let imp = imp?;
                    if let Some(t) = func_type_index(&imp.ty) {
                        s.imported_funcs += 1;
                        s.func_type_of.push(t);
                    }
                    match imp.ty {
                        TypeRef::Memory(m) => s.memories.push(m),
                        TypeRef::Global(g) => s.global_mutable.push(g.mutable),
                        _ => {}
                    }
                    s.imports.push(imp);
                }
            }
            Payload::FunctionSection(r) => {
                s.defined_funcs = r.count();
                for t in r {
                    s.func_type_of.push(t?);
                }
            }
            Payload::MemorySection(r) => {
                for m in r {
                    s.memories.push(m?);
                }
            }
            Payload::GlobalSection(r) => {
                for g in r {
                    s.global_mutable.push(g?.ty.mutable);
                }
            }
            Payload::TableSection(r) => {
                for t in r {
                    let t = t?;
                    s.table_elements += u128::from(t.ty.maximum.unwrap_or(t.ty.initial));
                }
            }
            Payload::StartSection { .. } => s.automatic_start = true,
            Payload::ExportSection(r) => {
                for e in r {
                    let e = e?;
                    s.exports.push(e);
                }
            }
            Payload::ElementSection(r) => s.element_segments = r.count(),
            Payload::DataSection(r) => s.data_segments = r.count(),
            Payload::CodeSectionEntry(body) => {
                let mut locals = 0u32;
                for l in body.get_locals_reader()? {
                    let (count, _ty) = l?;
                    locals = locals.saturating_add(count);
                }
                if locals > s.max_locals {
                    s.max_locals = locals;
                    s.max_locals_fn = s.imported_funcs + code_entries;
                }
                code_entries += 1;
            }
            Payload::CustomSection(c) => {
                s.local_debug |= c.name() == isoplane_contracts::guest::LOCAL_DEBUG_SECTION;
                if let KnownCustom::Name(names) = c.as_known() {
                    s.global_names = global_names(names);
                }
                s.custom_section_bytes += c.data().len() as u64;
                if c.data().len() as u64 > s.largest_custom.bytes {
                    s.largest_custom = CustomSection {
                        name: c.name(),
                        bytes: c.data().len() as u64,
                    };
                }
            }
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => s.nested = true,
            _ => {}
        }
    }
    Ok(s)
}

/// Engines ignore a malformed `name` section, and the names only label
/// violations, so a subsection that fails to parse contributes no names.
fn global_names(names: wasmparser::NameSectionReader<'_>) -> BTreeMap<u32, String> {
    names
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|name| match name {
            Name::Global(map) => Some(map),
            _ => None,
        })
        .flat_map(|map| map.into_iter().map_while(Result::ok))
        .map(|naming| (naming.index, naming.name.to_string()))
        .collect()
}
