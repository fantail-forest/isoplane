//! Debug authority is local, single-use and independent of the normal
//! publication path. Only explicitly admitted, uninstrumented code can bind.
use super::{AdmittedModule, ModuleProfile, ModulePurpose};
pub use crate::wasm_sandbox::platform::DebugStop;
use crate::wasm_sandbox::{
    store::{debug::DebugImage, ServingTemplate},
    WasmSandbox,
};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, Revision},
    lifecycle::{TemplateReference, TemplateScope},
};
use sha2::Digest;
use std::net::{Ipv4Addr, SocketAddr};
use {
    isoplane_contracts::identity::HostGrant,
    isoplane_providers::{
        application_secret_source::SettingsSnapshot, artifact_manager::TemplateLease,
    },
};

/// Preserve the debugger pause allowance independently of ordinary dispatches.
pub const DEBUG_BUDGET_MS: u32 = u32::MAX;

#[derive(Debug, thiserror::Error)]
pub enum DebugFault {
    #[error("the debugger requires a session-owned loopback endpoint with a bound port")]
    Endpoint,
    #[error("debug authorization does not match this session or module")]
    Denied,
    #[error("local debugger module has no initialization export")]
    MissingInitialize,
    #[error("the debug module does not match its admitted profile")]
    Incompatible,
}

/// The session owns a loopback listener and a frozen project grant.
/// The grant is consumed exactly once when opening registration.
pub struct DebugCapability {
    endpoint: SocketAddr,
    owner: String,
    policy: AppManifest,
    revision: Revision,
    grant: HostGrant,
}

impl DebugCapability {
    /// Also used before opening a project. The capability enforces the same
    /// rule when binding the endpoint to a particular revision.
    pub fn validate_endpoint(endpoint: SocketAddr) -> Result<(), DebugFault> {
        if endpoint.ip() != Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
            return Err(DebugFault::Endpoint);
        }
        Ok(())
    }

    pub fn for_session(
        endpoint: SocketAddr,
        owner: String,
        policy: AppManifest,
        settings: SettingsSnapshot,
    ) -> Result<Self, DebugFault> {
        Self::validate_endpoint(endpoint)?;
        let revision = settings.revision().clone();
        if revision.app != policy.name || !settings.destinations().is_empty() {
            return Err(DebugFault::Denied);
        }
        let grant = settings
            .authorize(&owner, &revision)
            .map_err(|_| DebugFault::Denied)?;
        Ok(Self {
            endpoint,
            owner,
            policy,
            revision,
            grant,
        })
    }
}

/// Immutable compiler output sealed against the sandbox that validated
/// the raw debug module. No restore, checkpoint or normal template API.
pub struct DebugModule {
    image: DebugImage,
    profile: ModuleProfile,
}

impl WasmSandbox {
    pub fn debug_module(
        &self,
        admission: &AdmittedModule,
        module: crate::wasm_sandbox::CompiledModule,
    ) -> Result<DebugModule, DebugFault> {
        let (code, profile) = module
            .bind(self, admission, ModulePurpose::Debug)
            .ok_or(DebugFault::Incompatible)?;
        if self.stores().pooled() {
            return Err(DebugFault::Incompatible);
        }
        Ok(DebugModule {
            image: DebugImage::new(self.stores().clone(), code)?,
            profile,
        })
    }
}

pub struct AuthorizedDebug {
    pub image: super::ExecutableLease,
    pub interrupt: DebugStop,
}

impl DebugModule {
    /// Bind once. The debug socket visible to the guest must be exactly
    /// the endpoint named by the session that supplied these settings.
    pub fn bind(self, capability: DebugCapability) -> Result<AuthorizedDebug, DebugFault> {
        let DebugCapability {
            endpoint,
            owner,
            policy,
            revision,
            grant,
        } = capability;
        let address = endpoint.to_string();
        let identity = self.image.identity_for(&address)?;
        if self.profile.memory_limit != policy.memory_limit()
            || self.profile.guest_memory_bytes != policy.guest_memory_bytes
            || self.profile.limits != policy.validation_limits
        {
            return Err(DebugFault::Incompatible);
        }
        let binding = postcard::to_allocvec(&(identity, &self.profile.runtime, &policy, address))
            .map_err(|_| DebugFault::Incompatible)?;
        let reference = TemplateReference {
            revision: revision.clone(),
            runtime: self.profile.runtime,
            scope: TemplateScope::Session,
            manifest_sha256: sha2::Sha256::digest(binding).into(),
            settings: grant.epoch().session_digest(),
        };
        let program = self.image.register(revision);
        let interrupt = program.interrupt();
        let image = ServingTemplate::debug(TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier: CodeTier::Fast,
            image: program,
        });
        Ok(AuthorizedDebug { image, interrupt })
    }
}
