//! The Rust fetch ABI has its own non-reusable number space. Only the
//! instance table allocates or borrows these slots. An asynchronous operation
//! carries a single-use claim and never holds the table lock while waiting.

use super::{GuestResourceTable, ResourceCount, ResourceError};
use crate::wasm_sandbox::api::{ResponseBody, ResultDelivery};
use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc, Weak,
};
use tokio::task::AbortHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::wasm_sandbox) struct BodyHandle(pub(in crate::wasm_sandbox) u32);

static NEXT_HANDLE: AtomicU32 = AtomicU32::new(1);

fn allocate_handle(next: &AtomicU32) -> Result<BodyHandle, ResourceError> {
    next.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map(BodyHandle)
        .map_err(|_| ResourceError::Quota)
}

type Body = Box<dyn ResponseBody>;
type Entries = Mutex<HashMap<BodyHandle, Slot>>;

enum Slot {
    Waiting {
        turn: Arc<()>,
        task: Option<AbortHandle>,
    },
    Delivering {
        turn: Arc<()>,
        body: Body,
        eof: bool,
    },
    Readable(Body),
}

impl Slot {
    fn belongs_to(&self, expected: &Arc<()>) -> bool {
        match self {
            Self::Waiting { turn, .. } | Self::Delivering { turn, .. } => {
                Arc::ptr_eq(turn, expected)
            }
            Self::Readable(_) => false,
        }
    }
}

/// No store, task or undelivered result can keep this owner alive.
#[derive(Default)]
pub(super) struct BodySlots(Option<Arc<Entries>>);

impl BodySlots {
    pub(super) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |entries| entries.lock().len())
    }

    pub(super) fn used(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn revoke(&mut self) {
        if let Some(entries) = self.0.take() {
            let retired = std::mem::take(&mut *entries.lock());
            for slot in retired.into_values() {
                if let Slot::Waiting {
                    task: Some(task), ..
                } = slot
                {
                    task.abort();
                }
            }
        }
    }
}

impl Drop for BodySlots {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl GuestResourceTable {
    pub(in crate::wasm_sandbox) fn has_bodies(&self) -> bool {
        self.generation.lock().bodies.len() != 0
    }

    pub(in crate::wasm_sandbox) fn reserve_body(
        &self,
        owner: InstanceId,
    ) -> Result<BodyClaim, ResourceError> {
        let mut live = self.generation.lock();
        live.check_owner(owner)?;
        live.check_quota(ResourceCount(1))?;
        let handle = allocate_handle(&NEXT_HANDLE)?;
        let entries = live.bodies.0.get_or_insert_with(Arc::default);
        let (claim, slot) = BodyClaim::waiting(entries, handle);
        entries.lock().insert(handle, slot);
        Ok(claim)
    }

    pub(in crate::wasm_sandbox) fn read_body(
        &self,
        owner: InstanceId,
        handle: BodyHandle,
    ) -> Result<(BodyClaim, Body), ResourceError> {
        let live = self.generation.lock();
        live.check_owner(owner)?;
        let entries = live.bodies.0.as_ref().ok_or(ResourceError::InvalidHandle)?;
        let mut slots = entries.lock();
        match slots.remove(&handle) {
            Some(Slot::Readable(body)) => {
                let (claim, waiting) = BodyClaim::waiting(entries, handle);
                slots.insert(handle, waiting);
                Ok((claim, body))
            }
            Some(in_flight) => {
                slots.insert(handle, in_flight);
                Err(ResourceError::InvalidHandle)
            }
            None => Err(ResourceError::InvalidHandle),
        }
    }
}

/// A late spawn can attach only to the exact fetch or read that launched it.
#[derive(Clone)]
pub(in crate::wasm_sandbox) struct Attachment {
    owner: Weak<Entries>,
    handle: BodyHandle,
    turn: Arc<()>,
}

impl Attachment {
    pub(in crate::wasm_sandbox) fn attach(self, task: AbortHandle) {
        if let Some(entries) = self.owner.upgrade() {
            if let Some(Slot::Waiting {
                turn,
                task: registered,
            }) = entries.lock().get_mut(&self.handle)
            {
                if registered.is_none() && Arc::ptr_eq(turn, &self.turn) {
                    *registered = Some(task);
                    return;
                }
            }
        }
        task.abort();
    }
}

/// The claim moves into the result. Abandoning that result disposes the
/// socket. Only taking a non-terminal result unlocks the next read.
pub(in crate::wasm_sandbox) struct BodyClaim(Attachment);

impl BodyClaim {
    fn waiting(entries: &Arc<Entries>, handle: BodyHandle) -> (Self, Slot) {
        let turn = Arc::new(());
        let claim = Self(Attachment {
            owner: Arc::downgrade(entries),
            handle,
            turn: turn.clone(),
        });
        (claim, Slot::Waiting { turn, task: None })
    }

    pub(in crate::wasm_sandbox) fn attachment(&self) -> Attachment {
        self.0.clone()
    }

    pub(in crate::wasm_sandbox) fn handle(&self) -> BodyHandle {
        self.0.handle
    }

    pub(in crate::wasm_sandbox) fn stage(
        self,
        body: Body,
        eof: bool,
    ) -> Result<Self, ResourceError> {
        let entries = self.0.owner.upgrade().ok_or(ResourceError::Closed)?;
        let mut slots = entries.lock();
        let slot = slots.get_mut(&self.handle()).ok_or(ResourceError::Closed)?;
        if !slot.belongs_to(&self.0.turn) {
            return Err(ResourceError::InvalidHandle);
        }
        *slot = Slot::Delivering {
            turn: self.0.turn.clone(),
            body,
            eof,
        };
        Ok(self)
    }

    fn finish(&self, taken: bool) {
        let Some(entries) = self.0.owner.upgrade() else {
            return;
        };
        let mut slots = entries.lock();
        if !slots
            .get(&self.handle())
            .is_some_and(|slot| slot.belongs_to(&self.0.turn))
        {
            return;
        }
        match slots.remove(&self.handle()) {
            Some(Slot::Delivering {
                body, eof: false, ..
            }) if taken => {
                slots.insert(self.handle(), Slot::Readable(body));
            }
            retired => {
                drop(slots);
                drop(retired);
            }
        }
    }
}

impl ResultDelivery for BodyClaim {
    fn delivered(&mut self) {
        self.finish(true);
    }
}

impl Drop for BodyClaim {
    fn drop(&mut self) {
        self.finish(false);
    }
}

#[cfg(test)]
mod tests;
