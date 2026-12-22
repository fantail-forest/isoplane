//! One set of guest bindings per live dispatch. Only scheduling selects the
//! current scope. An import can target a peer without changing that selection.
use crate::wasm_sandbox::{
    api::{ControlSignal, OperationContext},
    streams::{Exchange, ReplySettlement, ReplyStream, UploadReader},
    NetworkLifetime,
};
use isoplane_contracts::identity::{DispatchId, InvocationId};
#[cfg(feature = "rust-guests")]
use std::sync::atomic::AtomicU64;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
};

use super::InstancePlatform;
mod cancellation;
use cancellation::Cancellation;

/// Only the active caller's platform state is visible at a guest entry.
pub struct DispatchScope {
    cancellation: Cancellation,
    operations: Option<OperationContext>,
    exchange: Exchange,
    log_bytes: AtomicU32,
    log_level_reported: AtomicBool,
    #[cfg(feature = "rust-guests")]
    trace_dropped: AtomicU64,
}
impl DispatchScope {
    #[cfg(feature = "test-util")]
    pub fn set_log_usage(&self, used: u32) {
        self.log_bytes.store(used, Ordering::Relaxed);
    }
    /// A turn that carries no caller-owned HTTP exchange.
    pub fn new(dispatch: DispatchId) -> Self {
        Self::bind(Exchange::new(dispatch))
    }

    /// Transfer the request to the selected dispatch before it can be scheduled.
    pub fn request(
        dispatch: DispatchId,
        invocation: InvocationId,
        upload: isoplane_contracts::streams::Upload,
        reply: Arc<ReplyStream>,
    ) -> Self {
        Self::bind(Exchange::request(
            dispatch,
            invocation,
            Some(UploadReader::new(upload)),
            Some(reply),
        ))
    }

    #[cfg(feature = "test-util")]
    pub fn scripted(
        dispatch: DispatchId,
        invocation: InvocationId,
        upload: Option<Arc<UploadReader>>,
        reply: Option<Arc<ReplyStream>>,
    ) -> Self {
        Self::bind(Exchange::request(dispatch, invocation, upload, reply))
    }

    pub(in crate::wasm_sandbox::platform) fn exchange(&self) -> &Exchange {
        &self.exchange
    }

    pub fn id(&self) -> DispatchId {
        self.exchange.dispatch()
    }
    pub fn close_upload(&self) {
        self.exchange.close_upload()
    }
    pub fn has_reply(&self) -> bool {
        self.exchange.reply().is_some()
    }
    pub fn reply_for(&self, invocation: InvocationId) -> Option<Arc<ReplyStream>> {
        self.exchange.reply_for(invocation)
    }

    #[cfg(feature = "test-util")]
    pub fn attach_upload(&self, upload: Arc<UploadReader>) {
        self.exchange.attach_upload(upload)
    }
    #[cfg(feature = "test-util")]
    pub fn attach_reply(&self, reply: Arc<ReplyStream>) {
        self.exchange.attach_reply(reply)
    }

    fn bind(exchange: Exchange) -> Self {
        Self {
            exchange,
            cancellation: Cancellation::default(),
            operations: None,
            log_bytes: AtomicU32::new(0),
            log_level_reported: AtomicBool::new(false),
            #[cfg(feature = "rust-guests")]
            trace_dropped: AtomicU64::new(0),
        }
    }
    pub(in crate::wasm_sandbox::platform) fn admit_log(&self, bytes: usize, limit: u32) -> bool {
        let n = u32::try_from(bytes).unwrap_or(u32::MAX);
        let previous = self
            .log_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_add(n))
            })
            .expect("the update closure always returns Some");
        previous.checked_add(n).is_some_and(|used| used <= limit)
    }

    pub(in crate::wasm_sandbox::platform) fn first_unknown_level(&self) -> bool {
        !self.log_level_reported.swap(true, Ordering::Relaxed)
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox::platform) fn first_dropped_span(&self) -> bool {
        self.trace_dropped
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            })
            .expect("the update closure always returns Some")
            == 0
    }

    #[cfg(all(feature = "rust-guests", feature = "test-util"))]
    pub fn dropped_spans(&self) -> u64 {
        self.trace_dropped.load(Ordering::Relaxed)
    }
}

impl DispatchScope {
    /// Lifetime of native operations started by this request, including
    /// work that can survive a healthy handover.
    pub fn lifetime(&self) -> NetworkLifetime {
        self.cancellation.network_lifetime()
    }

    /// A cancellation requested while running becomes visible at the next entry.
    pub fn request_cancellation(&self) -> bool {
        self.cancellation.request()
    }

    /// The host observes a cancellation immediately, before guest delivery.
    pub fn cancellation_requested(&self) -> bool {
        self.cancellation.is_requested()
    }

    /// Publish after the running slice returns or immediately while parked.
    pub fn deliver_cancellation(&self) {
        if self.cancellation.take_undelivered() {
            if let Some(operations) = &self.operations {
                operations.signal(ControlSignal::Cancellation);
            }
        }
    }

    pub(in crate::wasm_sandbox::platform) fn cancelled(&self) -> bool {
        self.cancellation.observed()
    }
}

/// The execution owner chooses how the dispatch leaves the platform.
pub enum DispatchExit {
    /// Response disposition was settled by the running turn.
    Settled,
    /// Withdraw the request and notify it before releasing its resources.
    Stop(&'static str),
    /// A worker unwound. Report the failure after closing the guest scope.
    Interrupted(&'static str),
}

pub(super) struct Dispatches {
    active: HashMap<DispatchId, Arc<DispatchScope>>,
    current: Arc<DispatchScope>,
    closed: bool,
}

impl Dispatches {
    // Notification and reservation share the same eligibility check.
    // Settlement may still need a dispatch after admission has closed.
    fn resumable(&self, id: DispatchId) -> Option<&Arc<DispatchScope>> {
        if self.closed {
            return None;
        }
        self.active.get(&id)
    }

    pub(super) fn new(outside: Arc<DispatchScope>) -> Self {
        Self {
            active: HashMap::new(),
            current: outside,
            closed: false,
        }
    }
}

/// A selected wake borrows its platform across the operation claim. Dropping
/// the selection leaves the current dispatch and slice clock untouched.
#[must_use]
pub struct ParkedDispatch<'a> {
    platform: &'a InstancePlatform,
    scope: Arc<DispatchScope>,
}

impl ParkedDispatch<'_> {
    /// Select only the original scope after a result is ready for delivery.
    pub fn resume(self, now_ms: u64) {
        self.platform.select(now_ms, self.scope);
    }
}

impl InstancePlatform {
    /// Bind retained work independently of the lifetime of an HTTP dispatch.
    /// Only the worker that owns this store can request a cooperative handoff.
    pub fn serving(
        mut self,
        retained: Option<OperationContext>,
        handoff: fn() -> bool,
        retire: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.retained)
            .expect("unshared before activation")
            .operations = retained;
        self.handoff = handoff;
        self.retire = Some(Box::new(retire));
        self
    }

    #[cfg(feature = "test-util")]
    pub fn observe_refusal(mut self, refusal: impl Fn() + Send + Sync + 'static) -> Self {
        self.refusal = Some(Box::new(refusal));
        self
    }

    /// Stop new work first. Unregister the instance and release its streams
    /// without holding the dispatch lock across cancellation or task drops.
    pub(in crate::wasm_sandbox) fn revoke(&self) {
        let active = {
            let mut dispatches = self.dispatches.lock();
            if dispatches.closed {
                return;
            }
            dispatches.closed = true;
            dispatches.active.values().cloned().collect::<Vec<_>>()
        };
        if let Some(retire) = &self.retire {
            retire();
        }
        for scope in active {
            scope.close_upload();
        }
        #[cfg(feature = "rust-guests")]
        {
            self.spans.clear();
        }
        self.resources.revoke();
        self.streams.clear();
    }

    /// Use a fresh observation scope for the turn. Its operation context
    /// stays bound to the same instance allowance and cancellation scope.
    pub fn start_background(&self, now_ms: u64) -> Arc<DispatchScope> {
        self.start_dispatch(
            now_ms,
            DispatchScope::new(DispatchId::BACKGROUND),
            self.retained.operations.clone(),
        )
    }

    /// Install a fresh invocation, including its pre-bound completion and
    /// accounting authority. Rejected entries receive no launch rights.
    pub fn start_dispatch(
        &self,
        now_ms: u64,
        mut scope: DispatchScope,
        operations: Option<OperationContext>,
    ) -> Arc<DispatchScope> {
        let mut dispatches = self.dispatches.lock();
        if dispatches.closed {
            return self.outside.clone();
        }
        scope.operations = operations;
        let scope = Arc::new(scope);
        let previous = dispatches.active.insert(scope.id(), scope.clone());
        dispatches.current = scope.clone();
        self.advance(now_ms);
        drop(dispatches);
        drop(previous);
        scope
    }

    /// A readiness notification does not need a hold on the request.
    pub fn can_wake(&self, dispatch: DispatchId) -> bool {
        self.dispatches.lock().resumable(dispatch).is_some()
    }

    /// Reserve the identity before the worker consumes the operation result.
    pub fn parked(&self, dispatch: DispatchId) -> Option<ParkedDispatch<'_>> {
        Some(ParkedDispatch {
            platform: self,
            scope: self.dispatches.lock().resumable(dispatch)?.clone(),
        })
    }

    fn select(&self, now_ms: u64, scope: Arc<DispatchScope>) {
        let mut dispatches = self.dispatches.lock();
        if dispatches.closed
            || !(Arc::ptr_eq(&scope, &self.outside)
                || dispatches
                    .active
                    .get(&scope.id())
                    .is_some_and(|live| Arc::ptr_eq(live, &scope)))
        {
            return;
        }
        dispatches.current = scope;
        self.advance(now_ms);
    }

    /// Identify the running dispatch for queue observations without
    /// retaining the request or its cancellation and delivery rights.
    pub fn current_dispatch(&self) -> DispatchId {
        self.dispatches.lock().current.id()
    }

    pub(in crate::wasm_sandbox::platform) fn current(&self) -> Arc<DispatchScope> {
        self.dispatches.lock().current.clone()
    }

    /// Resolve only an existing dispatch, without changing the running slice.
    pub fn dispatch(&self, dispatch: DispatchId) -> Option<Arc<DispatchScope>> {
        self.dispatches.lock().active.get(&dispatch).cloned()
    }

    pub(in crate::wasm_sandbox::platform) fn handoff_requested(&self) -> bool {
        (self.handoff)()
    }

    #[cfg(feature = "test-util")]
    pub(in crate::wasm_sandbox::platform) fn launch_refused(&self) {
        if let Some(observe) = &self.refusal {
            observe();
        }
    }

    pub(in crate::wasm_sandbox::platform) fn retained(&self) -> Arc<DispatchScope> {
        self.retained.clone()
    }

    pub(in crate::wasm_sandbox::platform) fn context_for<'a>(
        &self,
        owner: &'a DispatchScope,
    ) -> Option<&'a OperationContext> {
        let live = self.dispatches.lock();
        if live.closed
            || !(std::ptr::eq(owner, &*self.retained)
                || live
                    .active
                    .get(&owner.id())
                    .is_some_and(|active| std::ptr::eq(owner, &**active)))
        {
            return None;
        }
        owner.operations.as_ref()
    }

    pub(in crate::wasm_sandbox::platform) fn begin_slice(&self) {
        let current = self.current();
        let now = current
            .operations
            .as_ref()
            .map_or_else(tokio::time::Instant::now, OperationContext::reactor_now);
        self.resources.begin_slice(now);
        current.cancellation.begin_slice();
    }

    /// Detach the reply exactly once. The execution owner keeps the returned
    /// guard through any collateral teardown and its terminal decision.
    pub fn end_dispatch(
        &self,
        dispatch: DispatchId,
        exit: DispatchExit,
    ) -> Option<ReplySettlement> {
        let removed = {
            let mut scopes = self.dispatches.lock();
            if scopes.current.id() == dispatch {
                scopes.current = self.outside.clone();
            }
            scopes.active.remove(&dispatch)
        };
        let reply = removed
            .as_ref()
            .and_then(|scope| scope.exchange.take_reply())
            .map(|stream| stream.settlement());
        if let Some(scope) = removed {
            if let DispatchExit::Stop(reason) = exit {
                if let Some(reply) = &reply {
                    reply.fail(reason);
                }
                scope.request_cancellation();
            }
            scope.close_upload();
            #[cfg(feature = "rust-guests")]
            {
                let dropped_spans = scope.trace_dropped.load(Ordering::Relaxed);
                let abandoned_spans = self.spans.end_dispatch(dispatch);
                if abandoned_spans != 0 || dropped_spans != 0 {
                    tracing::debug!(tenant=%self.tenant(),instance=%self.instance(),dispatch=dispatch.number(),abandoned_spans,dropped_spans,"guest trace resources released");
                }
            }
        }
        self.streams.end_dispatch(dispatch);
        if let (DispatchExit::Interrupted(reason), Some(reply)) = (exit, &reply) {
            reply.fail(reason);
        }
        reply
    }

    #[cfg(feature = "test-util")]
    pub fn test_revoke(&self) {
        self.revoke();
    }

    #[cfg(feature = "test-util")]
    pub fn test_current(&self) -> Arc<DispatchScope> {
        self.current()
    }

    #[cfg(feature = "test-util")]
    pub fn test_retained(&self) -> Arc<DispatchScope> {
        self.retained()
    }

    #[cfg(feature = "test-util")]
    pub fn test_context(&self, scope: &DispatchScope) -> Option<OperationContext> {
        self.context_for(scope).cloned()
    }

    #[cfg(feature = "test-util")]
    pub fn between_dispatches(&self, now_ms: u64) {
        self.select(now_ms, self.outside.clone());
    }
}
