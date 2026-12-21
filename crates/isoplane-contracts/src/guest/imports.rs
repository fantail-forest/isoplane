/// Core-wasm module name that every Isoplane import lives under.
pub const HOST_MODULE: &str = "isoplane";

/// Names available to the guest SDK during runtime initialization.
pub const RUNTIME_INIT_CAPABILITIES: &[&str] = &[HostImport::ClockNowCoarse.name()];

pub use crate::guest::exports;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    I32,
    I64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sig {
    pub params: &'static [Ty],
    pub results: &'static [Ty],
}

/// Where an import's `(ptr, len)` buffer sits in its parameter list, and
/// which way the bytes flow. The raw signature cannot say: `(i32, i32)` is an
/// in-buffer for `abort`, an out-buffer for `entropy_fill`, and no buffer at
/// all for `http_body_read`, which takes `(handle, max_len)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufSpec {
    None,
    /// Guest to host: `(params[i], params[i+1])` is `(ptr, len)`, read out of
    /// guest memory for the duration of the call.
    In(u8),
    /// Host to guest: `(params[i], params[i+1])` is `(ptr, cap)`; the host
    /// fills a scratch buffer that the engine copies into guest memory.
    Out(u8),
}

/// Maximum payload for input-buffer imports without their own response byte budget.
pub const MAX_IN_BUFFER_BYTES: usize = 16 << 20;

/// Maximum guest bytes read for an abort diagnostic.
pub const MAX_ABORT_MESSAGE_BYTES: usize = 4096;

/// The most an out-buffer import may ask the host to produce in one call.
/// Resource limits cap the guest's own memory; this caps what the guest can make
/// the host allocate on its behalf.
pub const MAX_OUT_BUFFER_BYTES: usize = 1 << 20;

/// Maximum encoded activation configuration size, bounded by the output-buffer limit.
pub const MAX_RUNTIME_CONFIGURATION_BYTES: usize = MAX_OUT_BUFFER_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    Sync,
    /// Returns a future id immediately. No import waits.
    Future,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Core,
    Observe,
    Clock,
    Entropy,
    Http,
    Response,
    Socket,
    #[cfg(feature = "rust-guests")]
    Ctx,
}

#[derive(Debug, Clone, Copy)]
pub struct ImportDef {
    /// Service bound by the linker.
    #[cfg(feature = "host")]
    pub operation: HostImport,
    pub name: &'static str,
    pub group: Group,
    pub sig: Sig,
    pub kind: ImportKind,
    pub buf: BufSpec,
    /// Results may contain sensitive data, including copies retained in guest state.
    pub sensitive: bool,
    /// Admitted by the unconditional initialization import set. Context policy
    /// separately permits application entropy and selected serving capabilities.
    pub init_visible: bool,
    /// The managed SDK calls this import, so its `DllImport` declaration is
    /// generated. Mono's P/Invoke table takes a reference to every declared
    /// import, so marking one managed code does not call makes both shared
    /// runtime modules import it; leaving one it calls unmarked fails the
    /// SDK's build.
    pub managed: bool,
    /// What the capability is for, for a tenant reading a manifest. Required for every declaration.
    pub why: &'static str,
}

const I32: Ty = Ty::I32;
const I64: Ty = Ty::I64;

const BUF_TO_VOID: Sig = Sig {
    params: &[I32, I32],
    results: &[],
};
const BUF_TO_I32: Sig = Sig {
    params: &[I32, I32],
    results: &[I32],
};

const fn sync(sig: Sig) -> (ImportKind, Sig) {
    (ImportKind::Sync, sig)
}

const fn future(params: &'static [Ty]) -> (ImportKind, Sig) {
    (
        ImportKind::Future,
        Sig {
            params,
            results: &[I64],
        },
    )
}

impl ImportDef {
    const fn declare(
        #[cfg(feature = "host")] operation: HostImport,
        name: &'static str,
        group: Group,
        signature: (ImportKind, Sig),
        why: &'static str,
    ) -> Self {
        Self {
            #[cfg(feature = "host")]
            operation,
            name,
            group,
            kind: signature.0,
            sig: signature.1,
            buf: BufSpec::In(0),
            sensitive: false,
            init_visible: false,
            managed: false,
            why,
        }
    }
}

// Keep the typed dispatch and the external ABI in the same declaration.
// The discriminant indexes this build's table only. It never crosses the ABI.
macro_rules! imports {
    ($($(#[$attr:meta])* $op:ident($name:literal, $group:ident, $sig:expr, $why:literal $(, $field:ident: $v:expr)*)),* $(,)?) => {
        /// A service identified when the guest module is linked.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum HostImport {
            $($(#[$attr])* #[doc = $why] $op,)*
        }

        /// Signatures, policy and SDK metadata for the enabled imports.
        pub const IMPORTS: &[ImportDef] = &[
            $($(#[$attr])* ImportDef {
                $($field: $v,)*
                ..ImportDef::declare(
                    #[cfg(feature = "host")] HostImport::$op,
                    $name, Group::$group, $sig, $why,
                )
            },)*
        ];
    };
}

impl HostImport {
    /// The same definition used by the validator, linker and generators.
    pub const fn definition(self) -> &'static ImportDef {
        &IMPORTS[self as usize]
    }

    /// External spelling for code generation and diagnostics.
    pub const fn name(self) -> &'static str {
        self.definition().name
    }
}

impl std::fmt::Display for HostImport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

imports! {
    SocketCall("socket_call", Socket, sync(Sig { params: &[I32, I32, I32], results: &[I64] }),
        "instance-owned outbound TCP operations; canonical scalar packet; connections are authorized by host egress policy", buf: BufSpec::None),
    PollCall("poll_call", Clock, sync(Sig { params: &[I32, I32, I32], results: &[I64] }),
        "nonblocking resource readiness and coarse deadlines; pending work wakes through host-owned futures", buf: BufSpec::None),
    FilesystemCall("filesystem_call", Core, sync(Sig { params: &[I32, I32, I32], results: &[] }),
        "read-only filesystem operations over the host-declared platform files; arguments are canonical scalars in a guest u64 array; all filesystem records remain in guest memory", init_visible: true, buf: BufSpec::None),
    MemoryLimitBytes("memory_limit_bytes", Core, sync(Sig { params: &[], results: &[I64] }),
        "effective total linear-memory ceiling in bytes, including the module maximum; available before runtime initialization so guest collectors observe the enforced budget", init_visible: true, buf: BufSpec::None),
    Abort("abort", Core, sync(BUF_TO_VOID),
        "guest panic; available at init so a failed pre-initialization reports usefully rather than \
         trapping anonymously", init_visible: true, managed: true),
    RuntimeConfigGet("runtime_config_get", Core, sync(BUF_TO_I32),
        "deployment-bound JSON configuration from the application owner; returns the full \
             byte length for a zero-length sizing probe; available during preparation and activation", sensitive: true, init_visible: true, managed: true, buf: BufSpec::Out(0)),
    NativeIoDispatch("native_io_dispatch", Core, sync(Sig { params: &[I64], results: &[] }),
        "sets the logical dispatch for native I/O in this slice; zero restores slice ownership and the instance-work ID charges background work", buf: BufSpec::None, managed: true),
    WorkerHandoff("worker_handoff", Core, sync(Sig { params: &[], results: &[I32] }),
        "asks the runtime to return to the scheduler at a continuation boundary under contention", buf: BufSpec::None, managed: true),
    DispatchReady("dispatch_ready", Core, future(&[I64]),
        "a host future owned by another dispatch in progress on the instance, completed once the current slice \
         ends, so a slice that made that dispatch's work ready can have it run in a slice of its own; 0 when no \
         such dispatch is in progress", buf: BufSpec::None, managed: true),
    LogEmit("log_emit", Observe, sync(Sig { params: &[I32, I32, I32], results: &[] }),
        "structured log at `trace=0` .. `error=4`, any other level being recorded as `error`; worker \
         occupancy counts against the dispatch budget, which is what stops log-as-compute abuse", buf: BufSpec::In(1), init_visible: true, managed: true),
    #[cfg(feature = "rust-guests")]
    TraceSpanBegin("trace_span_begin", Observe, sync(BUF_TO_I32),
        "opens a trace span for work inside one dispatch; returns a positive id or 0 when the instance trace count or name-byte allowance is exhausted"),
    #[cfg(feature = "rust-guests")]
    TraceSpanEnd("trace_span_end", Observe, sync(Sig { params: &[I32], results: &[] }),
        "closes the span with that id; 0 and unknown ids have no effect; the host releases unfinished spans when their dispatch ends", buf: BufSpec::None),
    ClockNowCoarse("clock_now_coarse", Clock, sync(Sig { params: &[], results: &[I64] }),
        "millisecond wall clock, monotonic per instance and fixed throughout each serving slice; \
         the engine samples the binding at slice entry and after future-returning imports", buf: BufSpec::None),
    #[cfg(feature = "rust-guests")]
    ClockDeadlineIn("clock_deadline_in", Clock, future(&[I64]),
        "a timer as a host future, so waiting is never a guest loop burning budget", buf: BufSpec::None),
    EntropyFill("entropy_fill", Entropy, sync(BUF_TO_VOID),
        "fresh bytes from the host-resident CSPRNG for each supported draw, including application initialization; \
         values or generators the guest captures still require activation-time handling", buf: BufSpec::Out(0)),
    #[cfg(feature = "rust-guests")]
    HttpFetch("http_fetch", Http, future(&[I32, I32]),
        "Issues an outbound request through the host egress policy and completes with its response head."),
    #[cfg(feature = "rust-guests")]
    HttpBodyRead("http_body_read", Http, future(&[I32, I32]),
        "reads the next chunk of an outbound response body through a host future", buf: BufSpec::None),
    FutureCancel("future_cancel", Core, sync(Sig { params: &[I64], results: &[] }),
        "discards this instance's pending or ready but undelivered result and aborts pending work. Unknown, delivered and foreign-instance ids have no effect", buf: BufSpec::None, managed: true),
    ReqBodyRead("req_body_read", Http, future(&[I32, I64]),
        "reads at most max bytes from the named dispatch's upload; max is positive, empty bytes mean EOF", buf: BufSpec::None, managed: true),
    ReqBodyCanHaveBody("req_body_can_have_body", Http, sync(Sig { params: &[I64], results: &[I32] }),
        "whether HTTP framing permits content for the named dispatch, including unknown-length uploads", buf: BufSpec::None, managed: true),
    RespNew("resp_new", Response, sync(Sig { params: &[I32, I32, I64], results: &[I32] }),
        "opens the named dispatch's response from a `ResponseHead` and returns its handle", managed: true),
    RespWrite("resp_write", Response, future(&[I32, I32, I32]),
        "appends a streamed chunk to an open response", buf: BufSpec::In(1), managed: true),
    RespFinish("resp_finish", Response, sync(Sig { params: &[I32], results: &[] }),
        "closes the response against further writes; the handle still names it at completion, and a \
         repeated finish has no effect", buf: BufSpec::None, managed: true),
    #[cfg(feature = "rust-guests")]
    UnsafeToTrap("unsafe_to_trap", Ctx, sync(Sig { params: &[I32], results: &[] }),
        "the runtime layer's unsafe-to-trap bit, set around GC phases and scheduler queue \
         mutations. Grace entry defers while it is set and the hard deadline ignores it, so a \
         pinned bit buys exactly the grace window and nothing more", buf: BufSpec::None),
}

pub fn lookup(name: &str) -> Option<&'static ImportDef> {
    IMPORTS.iter().find(|i| i.name == name)
}

pub fn is_declared(module: &str, field: &str) -> bool {
    module == HOST_MODULE && lookup(field).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for i in IMPORTS {
            assert!(seen.insert(i.name), "duplicate import {}", i.name);
        }
    }

    #[test]
    fn unconditional_initialization_imports_exclude_runtime_capability_groups() {
        let io = [Group::Http, Group::Socket, Group::Clock, Group::Entropy];
        for i in IMPORTS.iter().filter(|i| i.init_visible) {
            assert!(
                !io.contains(&i.group),
                "unconditional initialization metadata grants a runtime capability via {}",
                i.name
            );
        }
    }

    /// A `BufSpec` that disagrees with its signature would have the engine
    /// read a scalar as a pointer into guest memory.
    #[test]
    fn buffer_specs_agree_with_signatures() {
        for i in IMPORTS {
            let idx = match i.buf {
                BufSpec::None => continue,
                BufSpec::In(n) | BufSpec::Out(n) => n as usize,
            };
            assert!(
                idx + 1 < i.sig.params.len(),
                "{}: buffer at {} overruns a {}-param signature",
                i.name,
                idx,
                i.sig.params.len()
            );
            assert_eq!(
                (i.sig.params[idx], i.sig.params[idx + 1]),
                (Ty::I32, Ty::I32),
                "{}: (ptr, len) must be (i32, i32)",
                i.name
            );
        }
    }
}
