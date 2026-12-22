//! Inspection and host adapters for component tests and developer tools.
//! Shipped builds cannot enable these entry points.
#[cfg(feature = "test-util")]
pub use super::network::fixture::{ConnectedPeer, Output};
#[cfg(target_os = "linux")]
pub use super::runtime::PublishedBaseline;
#[cfg(all(feature = "local-debug", feature = "test-util"))]
pub use super::store::DebugProgram;
pub use super::{
    admission::{ModuleAdmission, ENGINE_FEATURES},
    entry::clock::with_clock_failure,
    image::{
        checkpoint, BackingFault, CapturedState, GlobalValue, MemoryLayer, ReloadedTemplateDiffers,
        SnapshotError, TemplateImage, IMAGE_PAGE_BYTES,
    },
    network::{ConnectAttempt, SocketOperation, TcpConnector},
    platform::{
        ApplicationPolicy, BindingError, GuestImport, InitializationBindings, NativeRequest,
        PlatformServices, ServingPlatform,
    },
    resources::{GuestResourceTable, HandleRequest, ResourceCount, ResourceLimits},
    store::{
        reservation::ReservedMapping, ActivationImage, InstanceSource, PrivateStore, StoreBackend,
    },
    streams::{Response, ResponseError, UploadReader},
};
