//! Allocate a guest entry and its quota together. Each dispatch has
//! separate slots for its coalesced cancellation and continuation.
use super::{
    ControlSignal, Operation, OperationAccount, OperationGeneration, OperationKey, OperationKind,
    OperationLimit, OperationOwner, OperationSet, OperationTicket, PendingCapScope, PendingWait,
    Progress,
};

impl OperationAccount {
    /// Registration, quota reservation and publication are a single
    /// transition under the account lock. No host task exists yet.
    pub(super) fn register(
        &self,
        state: &mut OperationSet,
        owner: OperationOwner,
        limit: u32,
        kind: OperationKind,
        import: &'static str,
    ) -> Result<OperationTicket, OperationLimit> {
        let instance_limit = OperationLimit {
            scope: PendingCapScope::Instance,
            limit: self.entry_limit,
            outstanding: state.retained,
        };
        if state.closed || state.retained >= self.entry_limit {
            return Err(instance_limit);
        }
        let outstanding = state.receivers.get(&owner).map_or(0, |scope| scope.pending);
        if outstanding >= limit {
            return Err(OperationLimit {
                scope: PendingCapScope::Dispatch,
                limit,
                outstanding,
            });
        }
        let generation = state.bind(owner).ok_or(instance_limit)?;
        let id = self.ids.issue().ok_or(instance_limit)?;
        let ticket = OperationTicket {
            id,
            owner,
            generation,
            kind,
        };
        let trace = PendingWait {
            #[cfg(any(test, feature = "test-util"))]
            import,
            span: tracing::info_span!("host_future_wait",
                instance = %self.instance(), dispatch_id = owner.dispatch().number(), future_id = id.number(), import,
                outcome = tracing::field::Empty),
            outcome: "discarded",
        };
        let entry = Operation {
            key: OperationKey::Guest(ticket),
            receiver: owner,
            progress: Progress::Pending(Some(trace)),
            task: None,
        };
        state.entries.insert(id, entry);
        state.retained += 1;
        state.receivers.entry(owner).or_default().pending += 1;
        Ok(ticket)
    }

    pub(super) fn alloc_control(
        &self,
        state: &mut OperationSet,
        owner: OperationOwner,
        signal: ControlSignal,
        generation: OperationGeneration,
    ) -> Option<OperationKey> {
        let bound = state
            .receivers
            .get_mut(&owner)
            .filter(|bound| bound.generation == Some(generation))?;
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
                receiver: owner,
                progress: Progress::Pending(None),
                task: None,
            },
        );
        Some(key)
    }
}
