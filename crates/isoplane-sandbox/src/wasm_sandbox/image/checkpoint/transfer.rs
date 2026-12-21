use super::{
    backing::{LocalSnapshotStorage, SnapshotBytes, SnapshotReservation, SnapshotStorage},
    codec::{self, Snapshot, SnapshotShape},
    Binding, Result,
};
use crate::wasm_sandbox::{
    image::{state::CapturedState, BackingFault, TemplateImage},
    store::{PrivateStore, StoreBackend},
};
use std::{ops::Range, path::Path};

/// Detached state between calls. Cloning it creates an independent guest
/// image. Neither the worker nor the guest store has to stay alive.
#[derive(Clone)]
pub struct GuestSnapshot {
    mutable: CapturedState,
    memory: Vec<u8>,
}

impl GuestSnapshot {
    pub fn capture(guest: &mut PrivateStore) -> Result<Self> {
        anyhow::ensure!(guest.is_capture_eligible(), "guest has no completed return");
        let mutable = guest.capture_mutable_state()?;
        let memory = guest.memory().to_vec();
        if guest.backing_failed() {
            return Err(BackingFault.into());
        }
        Ok(Self { mutable, memory })
    }

    pub fn restore(&self, guest: &mut PrivateStore) -> Result<()> {
        guest.restore_mutable_state(&self.mutable)?;
        let memory = guest.memory();
        anyhow::ensure!(
            memory.len() == self.memory.len(),
            "snapshot dimensions changed"
        );
        memory.copy_from_slice(&self.memory);
        Ok(())
    }

    /// All pages of a detached image must participate in the comparison.
    pub fn save(self, template: &TemplateImage, root: &Path) -> Result<LocalCheckpoint> {
        LocalCheckpoint::write(
            root,
            template,
            self.memory.len() as u64,
            self.mutable,
            &self.memory,
            None,
        )
    }
}

/// A reserved file of changes against one template. Validate the binding,
/// grow memory and restore globals before applying the recorded page runs.
pub struct LocalCheckpoint {
    storage: Box<dyn SnapshotReservation>,
}

impl LocalCheckpoint {
    /// A live mapping can narrow comparison to pages privately copied by the guest.
    pub fn capture(
        guest: &mut PrivateStore,
        template: &TemplateImage,
        root: &Path,
        memory_ceiling: u64,
    ) -> Result<Self> {
        anyhow::ensure!(guest.is_capture_eligible(), "guest has no completed return");
        let mutable = guest.capture_mutable_state()?;
        let changed = guest.changed_ranges();
        let saved = Self::write(
            root,
            template,
            memory_ceiling,
            mutable,
            guest.memory(),
            changed.as_deref(),
        )?;
        if guest.backing_failed() {
            return Err(BackingFault.into());
        }
        Ok(saved)
    }

    fn write(
        root: &Path,
        template: &TemplateImage,
        max_memory_bytes: u64,
        mutable: CapturedState,
        memory: &[u8],
        changed: Option<&[Range<u64>]>,
    ) -> Result<Self> {
        let bytes = codec::size_bound(SnapshotShape {
            max_memory_bytes,
            mutable_globals: mutable.globals.len(),
        })?;
        let mut storage = LocalSnapshotStorage::new(root)?.reserve(SnapshotBytes(bytes))?;
        codec::save(
            storage.as_mut(),
            Binding::new(template.identity(), template.abi_revision()),
            mutable,
            memory,
            &template.inner.image,
            changed,
        )?;
        if template.storage_failed() {
            return Err(BackingFault.into());
        }
        Ok(Self { storage })
    }

    pub fn restore(
        &mut self,
        template: &TemplateImage,
        target: &mut dyn StoreBackend,
    ) -> Result<()> {
        let binding = Binding::new(template.identity(), template.abi_revision());
        let saved = Snapshot::open(self.storage.as_mut(), binding)?;
        target.restore_mutable_state(saved.image())?;
        saved.apply(self.storage.as_mut(), target.memory())
    }
}
