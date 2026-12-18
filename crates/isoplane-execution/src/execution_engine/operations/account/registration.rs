//! Allocate a guest entry and its quota together. Each dispatch has
//! separate slots for its coalesced cancellation and continuation.
use super::{
    ControlSignal, Operation, OperationAccount, OperationGeneration, OperationId, OperationKey,
    OperationLimit, OperationOwner, OperationSet, PendingCapScope, PendingWait, Progress,
};

impl OperationAccount {
    /// Registration, quota reservation and publication are a single
    /// transition under the account lock. No host task exists yet.
    pub(super) fn register<T: Copy + Into<OperationKey>>(
        &self,
        state: &mut OperationSet,
        dispatch: u64,
        limit: u32,
        import: &'static str,
        issue: impl FnOnce(OperationId) -> T,
    ) -> Result<T, OperationLimit> {
        let instance_limit = OperationLimit {
            scope: PendingCapScope::Instance,
            limit: state.entry_limit,
            outstanding: state.retained,
        };
        if state.closed || state.retained >= state.entry_limit {
            return Err(instance_limit);
        }
        let outstanding = state.per_dispatch.get(&dispatch).copied().unwrap_or(0);
        if outstanding >= limit {
            return Err(OperationLimit {
                scope: PendingCapScope::Dispatch,
                limit,
                outstanding,
            });
        }
        let id = self.ids.issue().ok_or(instance_limit)?;
        let trace = PendingWait {
            span: tracing::info_span!("host_future_wait",
                instance = %self.instance(), dispatch_id = dispatch, future_id = id.0, import,
                outcome = tracing::field::Empty),
            outcome: "discarded",
        };
        let issued = issue(id);
        let entry = Operation {
            key: issued.into(),
            dispatch,
            #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
            import,
            progress: Progress::Pending(Some(trace)),
            task: None,
        };
        state.entries.insert(id, entry);
        state.retained += 1;
        *state.per_dispatch.entry(dispatch).or_default() += 1;
        Ok(issued)
    }

    pub(super) fn alloc_control(
        &self,
        state: &mut OperationSet,
        dispatch: u64,
        signal: ControlSignal,
        generation: OperationGeneration,
    ) -> Option<OperationKey> {
        let owner = OperationOwner::Dispatch {
            instance: self.instance(),
            dispatch,
        };
        let bound = state
            .generations
            .get_mut(&owner)
            .filter(|bound| bound.id == generation)?;
        let slot = match signal {
            ControlSignal::Continuation => &mut bound.continuation,
            ControlSignal::Cancellation => &mut bound.cancellation,
            ControlSignal::Background => return None,
        };
        let control = |id| OperationKey::Control {
            id,
            signal,
            generation,
        };
        if let Some(id) = *slot {
            return Some(control(id));
        }
        let id = self.ids.issue()?;
        *slot = Some(id);
        let key = control(id);
        state.entries.insert(
            id,
            Operation {
                key,
                dispatch,
                #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
                import: match signal {
                    ControlSignal::Continuation => "dispatch_ready",
                    _ => "ctx_cancel",
                },
                progress: Progress::Pending(None),
                task: None,
            },
        );
        Some(key)
    }
}
