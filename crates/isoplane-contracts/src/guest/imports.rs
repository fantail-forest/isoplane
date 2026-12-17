/// Core-wasm module name that every Isoplane import lives under.
pub const HOST_MODULE: &str = "isoplane";

/// Serving capabilities initialization may also use.
pub const RUNTIME_INIT_CAPABILITIES: &[&str] = &["clock_now_coarse"];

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
    /// What the capability is for, for a tenant reading a manifest. Required
    /// by `imp!` so a capability cannot be added without saying.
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

macro_rules! imp {
    ($name:literal, $group:ident, future($params:expr), $why:literal) => {{
        let sig = Sig {
            params: $params,
            results: &[I64],
        };
        ImportDef {
            kind: ImportKind::Future,
            ..imp!($name, $group, sig, $why)
        }
    }};
    ($name:literal, $group:ident, $sig:expr, $why:literal) => {
        ImportDef {
            name: $name,
            group: Group::$group,
            sig: $sig,
            kind: ImportKind::Sync,
            buf: BufSpec::In(0),
            sensitive: false,
            init_visible: false,
            managed: false,
            why: $why,
        }
    };
}

pub const IMPORTS: &[ImportDef] = &[
    ImportDef { buf: BufSpec::None, ..imp!("socket_call", Socket, Sig { params: &[I32, I32, I32], results: &[I64] },
        "instance-owned outbound TCP operations; canonical scalar packet; connections are authorized by host egress policy") },
    ImportDef { buf: BufSpec::None, ..imp!("poll_call", Clock, Sig { params: &[I32, I32, I32], results: &[I64] },
        "nonblocking resource readiness and coarse deadlines; pending work wakes through host-owned futures") },
    ImportDef { init_visible: true, buf: BufSpec::None,
        ..imp!("filesystem_call", Core, Sig { params: &[I32, I32, I32], results: &[] },
        "read-only filesystem operations over the host-declared platform files; arguments are canonical scalars in a guest u64 array; all filesystem records remain in guest memory") },
    // ---- core -------------------------------------------------------------
    ImportDef { init_visible: true, buf: BufSpec::None,
        ..imp!("memory_limit_bytes", Core, Sig { params: &[], results: &[I64] },
        "effective total linear-memory ceiling in bytes, including the module maximum; available before runtime initialization so guest collectors observe the enforced budget") },
    ImportDef { init_visible: true, managed: true, ..imp!("abort", Core, BUF_TO_VOID,
        "guest panic; available at init so a failed pre-initialization reports usefully rather than \
         trapping anonymously") },
    ImportDef {
        sensitive: true,
        init_visible: true,
        managed: true,
        ..ImportDef { buf: BufSpec::Out(0), ..imp!("runtime_config_get", Core, BUF_TO_I32,
            "deployment-bound JSON configuration from the application owner; returns the full \
             byte length for a zero-length sizing probe; available during preparation and activation") }
    },

    ImportDef { buf: BufSpec::None, managed: true, ..imp!("native_io_dispatch", Core, Sig { params: &[I64], results: &[] },
        "sets the logical dispatch for native I/O in this slice; zero restores slice ownership and the instance-work ID charges background work") },

    ImportDef { buf: BufSpec::None, managed: true, ..imp!("worker_handoff", Core, Sig { params: &[], results: &[I32] },
        "asks the runtime to return to the scheduler at a continuation boundary under contention") },

    ImportDef { buf: BufSpec::None, managed: true, ..imp!("dispatch_ready", Core, future(&[I64]),
        "a host future owned by another dispatch in progress on the instance, completed once the current slice \
         ends, so a slice that made that dispatch's work ready can have it run in a slice of its own; 0 when no \
         such dispatch is in progress") },

    // ---- observability ----------------------------------------------------
    ImportDef { buf: BufSpec::In(1), init_visible: true, managed: true, ..imp!("log_emit", Observe, Sig { params: &[I32, I32, I32], results: &[] },
        "structured log at `trace=0` .. `error=4`, any other level being recorded as `error`; worker \
         occupancy counts against the dispatch budget, which is what stops log-as-compute abuse") },
    #[cfg(feature = "rust-guests")]
    imp!("trace_span_begin", Observe, BUF_TO_I32,
        "opens a trace span for work inside one dispatch; returns a positive id or 0 when the instance trace count or name-byte allowance is exhausted"),
    #[cfg(feature = "rust-guests")]
    ImportDef { buf: BufSpec::None, ..imp!("trace_span_end", Observe, Sig { params: &[I32], results: &[] },
        "closes the span with that id; 0 and unknown ids have no effect; the host releases unfinished spans when their dispatch ends") },

    // ---- clock & entropy --------------------------------------------------
    ImportDef { buf: BufSpec::None, ..imp!("clock_now_coarse", Clock, Sig { params: &[], results: &[I64] },
        "millisecond wall clock, monotonic per instance and fixed throughout each serving slice; \
         the engine samples the binding at slice entry and after future-returning imports") },
    #[cfg(feature = "rust-guests")]
    ImportDef { buf: BufSpec::None, ..imp!("clock_deadline_in", Clock, future(&[I64]),
        "a timer as a host future, so waiting is never a guest loop burning budget") },
    ImportDef { buf: BufSpec::Out(0), ..imp!("entropy_fill", Entropy, BUF_TO_VOID,
        "fresh bytes from the host-resident CSPRNG for each supported draw, including application initialization; \
         values or generators the guest captures still require activation-time handling") },

    // ---- outbound http ----------------------------------------------------
    #[cfg(feature = "rust-guests")]
    imp!("http_fetch", Http, future(&[I32, I32]),
        "Issues an outbound request through the host egress policy and completes with its response head."),
    #[cfg(feature = "rust-guests")]
    ImportDef { buf: BufSpec::None, ..imp!("http_body_read", Http, future(&[I32, I32]),
        "reads the next chunk of an outbound response body through a host future") },

    ImportDef { buf: BufSpec::None, managed: true, ..imp!("future_cancel", Core, Sig { params: &[I64], results: &[] },
        "releases this instance's future and aborts its host operation; unknown, completed, or foreign-instance ids have no effect") },

    // ---- inbound request --------------------------------------------------
    ImportDef { buf: BufSpec::None, managed: true, ..imp!("req_body_read", Http, future(&[I32, I64]),
        "reads at most max bytes from the named dispatch's upload; max is positive, empty bytes mean EOF") },
    ImportDef { buf: BufSpec::None, managed: true, ..imp!("req_body_can_have_body", Http, Sig { params: &[I64], results: &[I32] },
        "whether HTTP framing permits content for the named dispatch, including unknown-length uploads") },

    // ---- inbound response -------------------------------------------------
    ImportDef { managed: true, ..imp!("resp_new", Response, Sig { params: &[I32, I32, I64], results: &[I32] },
        "opens the named dispatch's response from a `ResponseHead` and returns its handle") },
    ImportDef { buf: BufSpec::In(1), managed: true, ..imp!("resp_write", Response, future(&[I32, I32, I32]),
        "appends a streamed chunk to an open response") },
    ImportDef { buf: BufSpec::None, managed: true, ..imp!("resp_finish", Response, Sig { params: &[I32], results: &[] },
        "closes the response against further writes; the handle still names it at completion, and a \
         repeated finish has no effect") },

    // ---- the kill-cooperation ABI ------------------------------------------
    // Engine-owned rather than in the bindings vtable: the bit lives in the
    // engine's store, beside the meter the epoch callback compares against.
    // There is deliberately no import that reads the budget. SECURITY: a value
    // that falls while the guest runs is a clock, and side-channel attacks
    // need exactly that; a guest learns its budget ran out through
    // cancellation at its next slice.
    #[cfg(feature = "rust-guests")]
    ImportDef { buf: BufSpec::None, ..imp!("unsafe_to_trap", Ctx, Sig { params: &[I32], results: &[] },
        "the runtime layer's unsafe-to-trap bit, set around GC phases and scheduler queue \
         mutations. Grace entry defers while it is set and the hard deadline ignores it, so a \
         pinned bit buys exactly the grace window and nothing more") },
];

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
