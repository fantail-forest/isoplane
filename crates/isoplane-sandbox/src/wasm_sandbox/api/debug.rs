//! Debug authority is local, single-use and independent of the normal
//! publication path. Only explicitly admitted, uninstrumented code can bind.
use super::{AdmittedModule, ModuleProfile, ModulePurpose};
pub use crate::wasm_sandbox::store::debug::DebugStop;
use crate::wasm_sandbox::{
    image::InstanceSource, store::debug::DebugProgram, SandboxRuntime, TemplateImage, WasmSandbox,
};
use isoplane_contracts::{
    config::AppManifest,
    guest::filesystem::DEBUG_AGENT_PATH,
    identity::{CodeTier, Revision},
    lifecycle::{SettingsDigest, TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_secret_source::{HostGrant, SettingsSnapshot},
    artifact_manager::TemplateLease,
};
use sha2::Digest;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Weak},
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

pub(in crate::wasm_sandbox) struct DebugAdmission {
    issuer: Weak<SandboxRuntime>,
    policy: ModuleProfile,
}

impl DebugAdmission {
    pub(in crate::wasm_sandbox) fn new(engine: &WasmSandbox, policy: &ModuleProfile) -> Self {
        Self {
            issuer: Arc::downgrade(&engine.inner),
            policy: policy.clone(),
        }
    }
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
    pub fn for_session(
        endpoint: SocketAddr,
        owner: String,
        policy: AppManifest,
        settings: SettingsSnapshot,
    ) -> Result<Self, DebugFault> {
        if endpoint.ip() != Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
            return Err(DebugFault::Endpoint);
        }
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
    engine: Arc<WasmSandbox>,
    code: TemplateImage,
    profile: ModuleProfile,
}

impl WasmSandbox {
    pub fn debug_module(
        self: &Arc<Self>,
        admission: &AdmittedModule,
        code: TemplateImage,
    ) -> Result<DebugModule, DebugFault> {
        let approval = admission.debug.as_ref().ok_or(DebugFault::Denied)?;
        if !approval.issuer.ptr_eq(&Arc::downgrade(&self.inner))
            || approval.policy.purpose != ModulePurpose::Debug
            || self.inner.cfg.pooling
            || !code.is_raw_for(self)
            || admission.source().digest() != code.identity()
        {
            return Err(DebugFault::Incompatible);
        }
        if !code.has_initialize() {
            return Err(DebugFault::MissingInitialize);
        }
        Ok(DebugModule {
            engine: self.clone(),
            code,
            profile: approval.policy.clone(),
        })
    }
}

pub struct AuthorizedDebug {
    pub image: TemplateLease<Arc<dyn InstanceSource>>,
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
        if !self
            .engine
            .inner
            .cfg
            .platform_files
            .files()
            .iter()
            .any(|file| file.path == DEBUG_AGENT_PATH && file.bytes.as_ref() == address.as_bytes())
        {
            return Err(DebugFault::Denied);
        }
        if self.profile.memory_limit != policy.memory_limit()
            || self.profile.guest_memory_bytes != policy.guest_memory_bytes
            || self.profile.limits != policy.validation_limits
        {
            return Err(DebugFault::Incompatible);
        }
        let binding = postcard::to_allocvec(&(
            self.code.identity(),
            &self.profile.runtime,
            &policy,
            address,
        ))
        .map_err(|_| DebugFault::Incompatible)?;
        let reference = TemplateReference {
            revision: revision.clone(),
            runtime: self.profile.runtime,
            scope: TemplateScope::Session,
            manifest_sha256: sha2::Sha256::digest(binding).into(),
            settings: SettingsDigest(grant.epoch().0),
        };
        let program = DebugProgram::raw(self.engine, revision, self.code)?;
        let interrupt = program.interrupt();
        let image = TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier: CodeTier::Fast,
            image: Arc::new(program) as Arc<dyn InstanceSource>,
        };
        Ok(AuthorizedDebug { image, interrupt })
    }
}
