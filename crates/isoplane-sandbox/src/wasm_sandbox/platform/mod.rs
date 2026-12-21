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

use crate::wasm_sandbox::{
    api::{BindingError, GuestImport, InitializationBindings, PlatformServices},
    filesystem::GuestFileSystem,
};
use isoplane_contracts::{guest::imports::HostImport, lifecycle::CapabilityCount};
use std::collections::BTreeMap;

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

enum Services {
    Runtime(Box<dyn PlatformServices>),
    Initialization(Box<dyn InitializationBindings>),
}

impl PlatformAbstractionLayer {
    pub(super) fn runtime(services: Box<dyn PlatformServices>, files: GuestFileSystem) -> Self {
        Self::new(Services::Runtime(services), files)
    }

    #[cfg(feature = "local-debug")]
    pub(super) fn debugging(
        services: Box<dyn PlatformServices>,
        files: GuestFileSystem,
        wait: DebugWait,
    ) -> Self {
        let mut platform = Self::runtime(services, files);
        platform.debug_wait = Some(wait);
        platform
    }

    pub(super) fn initializing(
        services: Box<dyn InitializationBindings>,
        files: GuestFileSystem,
    ) -> Self {
        Self::new(Services::Initialization(services), files)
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

    pub(super) fn memory_limit_bytes(&self) -> Option<u64> {
        match &self.services {
            Services::Runtime(runtime) => runtime.memory_limit_bytes(),
            Services::Initialization(initializer) => initializer.memory_limit_bytes(),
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
        let Services::Initialization(initializer) = &self.services else {
            return Ok(());
        };
        let def = operation.definition();
        if def.init_visible {
            return Ok(());
        }
        let permitted = match operation {
            HostImport::EntropyFill => initializer.permits_entropy(),
            HostImport::SocketCall | HostImport::PollCall => initializer.permits_io(),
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

    pub(super) fn restore_prepared_resources(
        &mut self,
        resources: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), BindingError> {
        match &mut self.services {
            Services::Runtime(bindings) => bindings.restore_prepared_resources(resources),
            Services::Initialization(_) => Ok(()),
        }
    }

    pub(super) fn is_init_sandbox(&self) -> bool {
        matches!(self.services, Services::Initialization(_))
    }
    fn slice_clock_ms(&self) -> u64 {
        match &self.services {
            Services::Runtime(bindings) => bindings.slice_clock_ms(),
            Services::Initialization(bindings) => bindings.slice_clock_ms(),
        }
    }
    pub(super) fn begin_slice(&mut self) -> u64 {
        self.violation = None;
        match &mut self.services {
            Services::Runtime(bindings) => bindings.begin_slice(),
            Services::Initialization(bindings) => bindings.begin_slice(),
        }
        self.slice_clock_ms()
    }
    pub(super) fn end_slice(&mut self) {
        match &mut self.services {
            Services::Runtime(bindings) => bindings.end_slice(),
            Services::Initialization(_) => {}
        }
    }
    pub(super) fn enter_grace(&mut self) {
        match &mut self.services {
            Services::Runtime(bindings) => bindings.enter_grace(),
            Services::Initialization(_) => {}
        }
    }
    fn native_io(
        &mut self,
        request: NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        match &mut self.services {
            Services::Runtime(bindings) => {
                #[cfg(feature = "local-debug")]
                if let (
                    Some(wait),
                    NativeRequest::Handle(crate::wasm_sandbox::resources::HandleRequest::Poll(
                        handles,
                    )),
                ) = (&self.debug_wait, &request)
                {
                    return wait.poll(bindings.as_mut(), handles);
                }
                bindings.native_io(request)
            }
            Services::Initialization(bindings) => bindings.native_io(request),
        }
    }
    fn call_future(
        &mut self,
        call: GuestImport<'_>,
    ) -> Result<Option<super::OperationId>, BindingError> {
        match &mut self.services {
            Services::Runtime(bindings) => Ok(bindings.call_future(call)),
            Services::Initialization(_) => Err(BindingError::Unsupported(call.import.name())),
        }
    }
    fn call_sync(&mut self, call: GuestImport<'_>) -> Result<i64, BindingError> {
        match &mut self.services {
            Services::Runtime(bindings) => Ok(bindings.call_sync(call)),
            Services::Initialization(bindings) => bindings.call_sync(call),
        }
    }
    fn call_fill(&mut self, call: GuestImport<'_>, out: &mut [u8]) -> Result<i64, BindingError> {
        match &mut self.services {
            Services::Runtime(bindings) => bindings.call_fill(call, out),
            Services::Initialization(bindings) => bindings.call_fill(call, out),
        }
    }
}

/// Exact fills from a process-local, periodically reseeded generator.
mod entropy;

mod state;
#[cfg(any(test, feature = "test-util"))]
pub use state::ApplicationPolicy;
pub use state::{DispatchScope, InstancePlatform};
#[cfg(feature = "rust-guests")]
mod traces;

mod serving;
pub use serving::ServingPlatform;

/// The application's log lines, apart from the host's own records.
mod guest_log;
pub use guest_log::GUEST_LOG_TARGET;

mod native;
pub use native::NativeRequest;
