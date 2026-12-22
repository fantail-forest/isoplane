//! Store-local authority for every guest import, including direct WASI calls.
mod canonical;
#[cfg(feature = "local-debug")]
mod debug;
#[cfg(feature = "local-debug")]
pub use debug::DebugStop;
#[cfg(feature = "local-debug")]
pub(super) use debug::DebugWait;
mod initialization;
mod preparation;
pub(super) use initialization::InitializationPlatform;
pub use preparation::PreparationOperations;
mod invoke;
pub(super) use invoke::{HostCall, HostResult};

#[cfg(any(test, feature = "test-util"))]
mod fixtures;
#[cfg(any(test, feature = "test-util"))]
pub use fixtures::{InitializationBindings, PlatformServices};

use crate::wasm_sandbox::filesystem::GuestFileSystem;
use isoplane_contracts::{
    guest::{
        imports::HostImport,
        native_io::{Error, PreparedResources, Response},
    },
    lifecycle::CapabilityCount,
};
use std::collections::BTreeMap;

/// One invocation of a declared import.
#[derive(Debug)]
pub struct GuestImport<'a> {
    /// The service bound by the linker.
    pub import: isoplane_contracts::guest::imports::HostImport,
    /// The guest input borrowed for this call. Empty for imports that take only scalars.
    pub payload: &'a [u8],
    /// Non-buffer scalar arguments in declaration order.
    pub scalars: [u64; 3],
}

/// A synchronous binding refusal that the engine converts into a guest trap.
#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    /// The execution context cannot perform this operation.
    #[error("unsupported host binding: {0}")]
    Unsupported(&'static str),
    /// The guest supplied invalid arguments for an operation.
    #[error("invalid host binding request: {0}")]
    InvalidRequest(&'static str),
    /// The host could not obtain secure entropy for this draw.
    #[error("host entropy unavailable: {0}")]
    Entropy(#[source] std::io::Error),
}

/// Dropping this object leaves no capabilities on a retained mapping.
pub(super) struct PlatformAbstractionLayer {
    services: Services,
    #[cfg(feature = "local-debug")]
    debug_wait: Option<DebugWait>,
    files: GuestFileSystem,
    scratch: Vec<u8>,
    counts: BTreeMap<&'static str, u32>,
    violation: Option<&'static str>,
}

/// The store and the ABI adapter can lend this borrow for one import.
/// Only this module can use it. Callers cannot replace a bound service,
/// begin a slice or end the current one through an import.
pub(super) struct ImportScope<'a>(&'a mut PlatformAbstractionLayer);

/// Each store carries exactly one authority. Only harnesses can substitute a
/// service implementation for an instance or a private initialization.
pub(super) enum Services {
    Runtime(ServingPlatform),
    Initialization(InitializationPlatform),
    #[cfg(any(test, feature = "test-util"))]
    Fixture(Box<dyn PlatformServices>),
    #[cfg(any(test, feature = "test-util"))]
    InitializationFixture(Box<dyn InitializationBindings>),
}

impl Services {
    fn begin_slice(&mut self) {
        match self {
            Self::Runtime(host) => host.begin_slice(),
            Self::Initialization(host) => host.begin_slice(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture(host) => host.begin_slice(),
            #[cfg(any(test, feature = "test-util"))]
            Self::InitializationFixture(host) => host.begin_slice(),
        }
    }

    fn native_io(&mut self, request: NativeRequest) -> Result<Response, Error> {
        match self {
            Self::Runtime(host) => host.native_io(request),
            Self::Initialization(host) => host.native_io(request),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture(host) => host.native_io(request),
            #[cfg(any(test, feature = "test-util"))]
            Self::InitializationFixture(host) => host.native_io(request),
        }
    }
}

impl PlatformAbstractionLayer {
    pub(super) fn bind(
        mut services: Services,
        files: GuestFileSystem,
        prepared: &PreparedResources,
    ) -> Result<Self, BindingError> {
        match &mut services {
            Services::Runtime(host) => host.restore_prepared_resources(prepared)?,
            Services::Initialization(_) => {}
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => host.restore_prepared_resources(prepared)?,
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(_) => {}
        }
        Ok(Self::new(services, files))
    }

    #[cfg(feature = "local-debug")]
    pub(super) fn debugging(services: Services, files: GuestFileSystem, wait: DebugWait) -> Self {
        let mut platform = Self::new(services, files);
        platform.debug_wait = Some(wait);
        platform
    }

    fn new(services: Services, files: GuestFileSystem) -> Self {
        Self {
            services,
            #[cfg(feature = "local-debug")]
            debug_wait: None,
            files,
            scratch: Vec::new(),
            counts: BTreeMap::new(),
            violation: None,
        }
    }

    pub(super) fn import_scope(&mut self) -> ImportScope<'_> {
        ImportScope(self)
    }

    pub(super) fn memory_limit_bytes(&self) -> Option<u64> {
        match &self.services {
            Services::Runtime(host) => Some(host.memory_limit_bytes()),
            Services::Initialization(host) => Some(host.memory_limit_bytes()),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => host.memory_limit_bytes(),
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(host) => host.memory_limit_bytes(),
        }
    }

    pub(super) fn initialization_calls(&self) -> Vec<CapabilityCount> {
        self.counts
            .iter()
            .map(|(import, calls)| CapabilityCount {
                import: import.to_string(),
                calls: *calls,
            })
            .collect()
    }

    pub(super) fn violation(&self) -> Option<&'static str> {
        self.violation
    }

    /// Check the phase before touching guest memory. Both ways to invoke a
    /// native operation pass through here exactly once.
    fn authorize(
        &mut self,
        operation: HostImport,
    ) -> Result<(), crate::wasm_sandbox::abi::AbiFault> {
        let def = operation.definition();
        if def.init_visible {
            return Ok(());
        }
        let (entropy, io) = match &self.services {
            Services::Initialization(host) => (host.permits_entropy(), host.permits_io()),
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(host) => (host.permits_entropy(), host.permits_io()),
            _ => return Ok(()),
        };
        let permitted = match operation {
            HostImport::EntropyFill => entropy,
            HostImport::SocketCall | HostImport::PollCall => io,
            HostImport::ClockNowCoarse => true,
            // Other serving services require an explicit initialization grant.
            _ => false,
        };
        let name = def.name;
        if !permitted {
            self.violation.get_or_insert(name);
            return Err(crate::wasm_sandbox::abi::AbiFault::Capability { import: name });
        }
        let count = self.counts.entry(name).or_default();
        *count = count.saturating_add(1);
        Ok(())
    }

    pub(super) fn is_init_sandbox(&self) -> bool {
        match self.services {
            Services::Initialization(_) => true,
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(_) => true,
            _ => false,
        }
    }

    fn slice_clock_ms(&self) -> u64 {
        match &self.services {
            Services::Runtime(host) => host.slice_clock_ms(),
            Services::Initialization(host) => host.slice_clock_ms(),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => host.slice_clock_ms(),
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(host) => host.slice_clock_ms(),
        }
    }

    pub(super) fn begin_slice(&mut self) -> u64 {
        self.violation = None;
        self.services.begin_slice();
        self.slice_clock_ms()
    }

    pub(super) fn end_slice(&mut self) {
        match &mut self.services {
            Services::Runtime(host) => host.end_slice(),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => host.end_slice(),
            Services::Initialization(_) => {}
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(_) => {}
        }
    }

    pub(super) fn enter_grace(&mut self) {
        match &mut self.services {
            Services::Runtime(host) => host.enter_grace(),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => host.enter_grace(),
            Services::Initialization(_) => {}
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(_) => {}
        }
    }

    fn native_io(&mut self, request: NativeRequest) -> Result<Response, Error> {
        #[cfg(feature = "local-debug")]
        if let (
            Some(wait),
            NativeRequest::Handle(crate::wasm_sandbox::resources::HandleRequest::Poll(handles)),
        ) = (&self.debug_wait, &request)
        {
            return wait.poll(&mut self.services, handles);
        }
        self.services.native_io(request)
    }

    fn call_future(
        &mut self,
        call: GuestImport<'_>,
    ) -> Result<Option<super::OperationId>, BindingError> {
        match &mut self.services {
            Services::Runtime(host) => Ok(host.call_future(call)),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => Ok(host.call_future(call)),
            _ => Err(BindingError::Unsupported(call.import.name())),
        }
    }

    fn call_sync(&mut self, call: GuestImport<'_>) -> Result<i64, BindingError> {
        match &mut self.services {
            Services::Runtime(host) => Ok(host.call_sync(call)),
            Services::Initialization(host) => host.call_sync(call),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => Ok(host.call_sync(call)),
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(host) => host.call_sync(call),
        }
    }

    fn call_fill(&mut self, call: GuestImport<'_>, out: &mut [u8]) -> Result<i64, BindingError> {
        match &mut self.services {
            Services::Runtime(host) => host.call_fill(call, out),
            Services::Initialization(host) => host.call_fill(call, out),
            #[cfg(any(test, feature = "test-util"))]
            Services::Fixture(host) => host.call_fill(call, out),
            #[cfg(any(test, feature = "test-util"))]
            Services::InitializationFixture(host) => host.call_fill(call, out),
        }
    }
}

/// Exact fills from a process-local, periodically reseeded generator.
mod entropy;

mod state;
#[cfg(any(test, feature = "test-util"))]
pub use state::ApplicationPolicy;
pub use state::{DispatchExit, DispatchScope, InstancePlatform, ParkedDispatch};
#[cfg(feature = "rust-guests")]
mod traces;

mod serving;
pub use serving::ServingPlatform;

/// The application's log lines, apart from the host's own records.
mod guest_log;
pub use guest_log::GUEST_LOG_TARGET;

mod native;
pub use native::NativeRequest;
