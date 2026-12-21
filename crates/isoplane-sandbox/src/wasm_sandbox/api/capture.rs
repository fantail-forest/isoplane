//! Only the application entrypoint can supply settings, application
//! files or a scoped native-operation table.
use isoplane_contracts::{guest::result::ResultRecord, identity::InstanceId};

/// Settings supplied only to an application initializer, under its memory grant.
pub(in crate::wasm_sandbox) struct InitializationSettings {
    pub values: isoplane_providers::application_secret_source::GuestSettings,
    pub memory_limit: u64,
    pub log_bytes: usize,
}

/// The data that survives private initialization. No store, service handles,
/// settings source or operation scope can travel to the image encoder.
pub(in crate::wasm_sandbox) struct InitializationRecord {
    pub memory_limit_bytes: u64,
    pub resources: isoplane_contracts::guest::native_io::PreparedResources,
    pub calls: Vec<isoplane_contracts::lifecycle::CapabilityCount>,
    pub logs: Vec<String>,
}

/// Preparation failures classified independently of guest error text.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// Preparation was explicitly cancelled.
    #[error("preparation cancelled")]
    Cancelled,
    #[error("preparation limit: initialization wall time")]
    Deadline,
    #[error("preparation limit: initialization occupancy")]
    Budget {
        completion: Option<crate::wasm_sandbox::Completion>,
    },
    #[error("initializer is pending without a host wake source")]
    NoWake,
    #[error("initialization retained native state: {0}")]
    UnsupportedResource(String),
    #[error("restored template differs from initialized {0}")]
    RestoreMismatch(&'static str),
    /// Preserve whether the runtime failed during guest entry or during
    /// isolated reconstruction after a successful final boundary.
    #[error("verifying runtime capture: {0}")]
    Verification(Box<Self>),
    #[error("storage fault while accessing the template")]
    StorageFault,
    #[error("initialization capacity: {0}")]
    Capacity(#[from] isoplane_contracts::capacity::CapacityError),
    /// Opening a preparation network requires the host resolver configuration.
    #[error("initializing the system resolver: {0}")]
    Resolver(#[source] super::DnsError),
    /// The module or the request was refused before anything ran.
    // The cause is part of each of these messages and not also a source: a
    // report that prints an error with its sources would otherwise repeat it.
    #[error("reading inputs failed: {0:#}")]
    Input(anyhow::Error),
    /// The engine the request describes could not be constructed.
    #[error("constructing the engine failed: {0:#}")]
    Engine(crate::wasm_sandbox::SandboxStartError),
    /// The prepared artifact could not be encoded.
    #[error("encoding the prepared artifact failed: {0:#}")]
    Artifact(anyhow::Error),
    /// Local preparation files could not be accessed.
    #[error("preparation I/O: {0}")]
    Io(#[source] std::io::Error),
    /// Request metadata or a state-equivalence invariant was invalid.
    #[error("invalid preparation request: {0}")]
    InvalidRequest(&'static str),
    /// The input or captured state could not be represented safely.
    #[error("preparation state: {0:#}")]
    State(anyhow::Error),
    /// Initialization did not return a successful empty-stack boundary.
    #[error("initializer ended with {completion:?}: {detail}")]
    Initialization {
        completion: crate::wasm_sandbox::Completion,
        detail: String,
    },
    /// Initialization called an import it is not permitted.
    #[error(
        "initialization called {import}, which an application may not call while it \
         initializes; move that operation out of initialization: {detail}"
    )]
    ForbiddenCapability {
        import: String,
        detail: String,
        completion: crate::wasm_sandbox::Completion,
    },
    /// A runtime's own initialization did what a baseline shared by every
    /// application on that runtime must not.
    #[error("runtime baseline {0}")]
    Baseline(&'static str),
    /// Prepared state could not be encoded.
    #[error("encoding preparation state: {0}")]
    Encoding(#[source] postcard::Error),
}

impl CaptureError {
    pub(in crate::wasm_sandbox) fn activation(error: super::ActivationError) -> Self {
        use super::ActivationError;
        match error {
            ActivationError::Capacity => {
                Self::Capacity(isoplane_contracts::capacity::CapacityError::Exhausted)
            }
            ActivationError::StorageFault(_) => Self::StorageFault,
            ActivationError::Corrupt(_)
            | ActivationError::Incompatible
            | ActivationError::MemoryLimit => Self::State(error.into()),
        }
    }

    pub(in crate::wasm_sandbox) fn mapping(error: anyhow::Error) -> Self {
        if error.is::<crate::wasm_sandbox::BackingFault>()
            || error.chain().any(|cause| cause.is::<std::io::Error>())
        {
            Self::StorageFault
        } else {
            Self::State(error)
        }
    }
}

/// Never reissued. A completion from a prior attempt cannot resume this one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PreparationId(InstanceId);

impl PreparationId {
    pub fn issue() -> Result<Self, CaptureError> {
        InstanceId::issue()
            .map(Self)
            .ok_or(CaptureError::InvalidRequest(
                "preparation identifiers exhausted",
            ))
    }
    pub fn instance(self) -> InstanceId {
        self.0
    }
}

/// The preparation waiter decides when every guest completion has been
/// delivered. Rearmable conditions can survive in a portable capture.
pub trait PreparationCompletion: super::OperationCompletion {
    fn can_capture(&self, owner: PreparationId) -> bool;
}

/// The execution owner may submit one step only at its matching boundary.
pub enum InitializationStep<'a> {
    Runtime,
    Application,
    Resume {
        owner: PreparationId,
        operation: super::OperationId,
        result: &'a ResultRecord,
    },
    Collect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitializationTurn {
    Runtime,
    Application,
    Resume,
    Collect,
    Complete,
}
