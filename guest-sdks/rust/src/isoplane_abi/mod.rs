pub use isoplane_contracts::config;
pub use isoplane_contracts::guest::{
    calls, exports, filesystem, local_debug_header, pal, status, ABI_REV, LOCAL_DEBUG_SECTION,
    PAGE_SIZE, WASM_PAGE_SIZE,
};

pub mod native_io;

pub mod imports {
    pub use super::exports;
    pub use isoplane_contracts::guest::imports::{
        is_declared, lookup, BufSpec, Group, ImportDef, ImportKind, Sig, Ty, HOST_MODULE, IMPORTS,
        MAX_ABORT_MESSAGE_BYTES, MAX_IN_BUFFER_BYTES, MAX_OUT_BUFFER_BYTES,
        MAX_RUNTIME_CONFIGURATION_BYTES, RUNTIME_INIT_CAPABILITIES,
    };
}

pub mod dispatch {
    pub use isoplane_contracts::guest::invocation::{
        DispatchKind, HttpRequest, ResponseHead, MAX_GUEST_HEADERS, MAX_GUEST_HEADER_BYTES,
    };

    /// Fix the two guest IDs at u64 even in struct literals with unsuffixed integers.
    pub type DispatchRecord = isoplane_contracts::guest::invocation::DispatchRecord;
}

pub use dispatch::{DispatchKind, DispatchRecord, HttpRequest, ResponseHead};

pub mod result {
    pub use isoplane_contracts::guest::result::{
        BodyChunk, FetchResponse, FutureError, ResultRecord,
    };

    /// A wake delivers an owned result to the guest.
    pub type WakeRecord = isoplane_contracts::guest::result::WakeRecord;
}
