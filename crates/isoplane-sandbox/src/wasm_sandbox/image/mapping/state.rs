//! Bind globals and tables to one live mapping. Only the image codec
//! interprets their order, values and identities during capture or restore.
use super::super::{state::GlobalValue, TemplateImage};
use crate::wasm_sandbox::{image::state::CapturedState, store::context::StoreState};
use anyhow::{bail, Context, Result};
use wasmtime::{Global, Memory, Ref, Store, Table};

/// Private exports and the watch over their linear memory. The store
/// keeps this entire state until just before it releases the address range.
pub(in crate::wasm_sandbox) struct MappedState {
    #[cfg(target_os = "linux")]
    storage: Option<super::super::fault::Watch>,
    globals: Vec<Global>,
    tables: Vec<Table>,
    baseline: TableBaseline,
}

impl MappedState {
    pub(in crate::wasm_sandbox) fn faulted(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .storage
            .as_ref()
            .is_some_and(super::super::fault::Watch::faulted);
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub(super) fn bind(
        store: &mut Store<StoreState>,
        globals: Vec<Global>,
        tables: Vec<Table>,
        #[cfg(target_os = "linux")] storage: Option<super::super::fault::Watch>,
    ) -> Result<Self> {
        let baseline = TableBaseline::capture(store, &tables)?;
        Ok(Self {
            #[cfg(target_os = "linux")]
            storage,
            globals,
            tables,
            baseline,
        })
    }

    pub(in crate::wasm_sandbox) fn reset_globals(
        &self,
        store: &mut Store<StoreState>,
        template: &TemplateImage,
    ) -> Result<()> {
        super::restore_globals(store, &self.globals, &template.inner)
    }

    pub(in crate::wasm_sandbox) fn capture(
        &self,
        store: &mut Store<StoreState>,
        memory: Memory,
        template: &TemplateImage,
    ) -> Result<CapturedState> {
        let mut globals = Vec::with_capacity(self.globals.len());
        for global in &self.globals {
            let value = global.get(&mut *store);
            globals.push(GlobalValue::of(value, &*store)?);
        }
        self.baseline.verify(store, &self.tables, &template.inner)?;
        Ok(CapturedState {
            globals,
            memory_pages: memory.size(&*store) as u32,
        })
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn restore(
        &self,
        store: &mut Store<StoreState>,
        memory: Memory,
        img: &CapturedState,
    ) -> Result<()> {
        // Grow first, so the delta pages the checkpoint codec writes through
        // `memory()` have somewhere to land.
        let cur = memory.size(&*store) as u32;
        if img.memory_pages > cur {
            memory
                .grow(&mut *store, (img.memory_pages - cur) as u64)
                .map_err(anyhow::Error::from)
                .context("growing linear memory to the captured size")?;
        }

        if img.globals.len() != self.globals.len() {
            bail!(
                "delta carries {} globals but this template has {}; a delta is only valid \
             against its own module hash and ABI rev",
                img.globals.len(),
                self.globals.len()
            );
        }
        for (g, v) in self.globals.iter().zip(&img.globals) {
            g.set(&mut *store, wasmtime::Val::from(*v))
                .map_err(anyhow::Error::from)
                .context("restoring a mutable global")?;
        }
        Ok(())
    }
}

// These identities are compared only inside the store that owns them; they are
// never serialized, dereferenced, or reused by another activation.
#[derive(PartialEq, Eq)]
struct FunctionIdentity(std::num::NonZeroUsize);

#[derive(PartialEq, Eq)]
enum TableEntry {
    Null,
    Function(FunctionIdentity),
}

struct TableBaseline(Vec<Vec<TableEntry>>);

impl TableBaseline {
    fn capture(store: &mut Store<StoreState>, tables: &[Table]) -> Result<Self> {
        let mut baseline = Vec::with_capacity(tables.len());
        for table in tables {
            let mut entries = Vec::with_capacity(table.size(&*store) as usize);
            for index in 0..table.size(&*store) {
                entries.push(table_entry(store, table, index)?);
            }
            baseline.push(entries);
        }
        Ok(Self(baseline))
    }

    fn verify(
        &self,
        store: &mut Store<StoreState>,
        tables: &[Table],
        template: &crate::wasm_sandbox::image::ImageBacking,
    ) -> Result<()> {
        for (index, table) in tables.iter().enumerate() {
            let baseline = self
                .0
                .get(index)
                .context("table baseline missing from its live store")?;
            let name = &template.tables[index].name;
            let size = table.size(&*store);
            if size as usize != baseline.len() {
                return Err(
                    crate::wasm_sandbox::image::state::SnapshotError::TableMutation {
                        table: name.clone(),
                        slot: None,
                    }
                    .into(),
                );
            }
            for (slot, expected) in baseline.iter().enumerate() {
                if table_entry(store, table, slot as u64)? != *expected {
                    return Err(
                        crate::wasm_sandbox::image::state::SnapshotError::TableMutation {
                            table: name.clone(),
                            slot: Some(slot as u64),
                        }
                        .into(),
                    );
                }
            }
        }
        Ok(())
    }
}

fn table_entry(store: &mut Store<StoreState>, table: &Table, index: u64) -> Result<TableEntry> {
    match table
        .get(&mut *store, index)
        .context("live table slot disappeared")?
    {
        Ref::Func(None) => Ok(TableEntry::Null),
        Ref::Func(Some(function)) => Ok(TableEntry::Function(FunctionIdentity(
            std::num::NonZeroUsize::new(function.to_raw(store) as usize)
                .context("a non-null function reference has no identity")?,
        ))),
        _ => bail!("table slot {index} is not a function reference and cannot be captured"),
    }
}
