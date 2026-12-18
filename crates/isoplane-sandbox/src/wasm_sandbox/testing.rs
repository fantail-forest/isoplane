//! Inspection and host adapters for component tests and developer tools.
//! Shipped builds cannot enable these entry points.
#[cfg(target_os = "linux")]
pub use super::image::runtime::PublishedBaseline;
#[cfg(feature = "test-util")]
pub use super::network::fixture::{ConnectedPeer, Output};
#[cfg(feature = "rust-guests")]
pub use super::resources::DEADLINE_IMPORT;
#[cfg(all(feature = "local-debug", feature = "test-util"))]
pub use super::store::DebugProgram;
pub use super::{
    admission::{ModuleAdmission, ENGINE_FEATURES},
    api::{BindingError, GuestImport, InitializationBindings, PlatformServices, ResourceOwner},
    entry::clock::with_clock_failure,
    image::{
        checkpoint,
        state::{CapturedState, GlobalValue, SnapshotError},
        BackingFault, MemoryLayer, ReloadedTemplateDiffers, TemplateImage, IMAGE_PAGE_BYTES,
    },
    network::{ConnectAttempt, LocalConnections},
    platform::{ApplicationPolicy, NativeResources, ServingPlatform},
    resources::{ResourceCount, ResourceLimits},
    store::{
        reservation::ReservedMapping, ActivationImage, InstanceSource, PrivateStore, StoreBackend,
    },
    streams::handles::{ReplyHandles, Response, ResponseError},
};
