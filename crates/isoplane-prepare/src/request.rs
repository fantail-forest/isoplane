use isoplane_sandbox::wasm_sandbox::api::ModuleInput;

use isoplane_sandbox::wasm_sandbox::SandboxProfile;

use crate::Initialization;
use isoplane_contracts::identity::RuntimeVersion;

/// Immutable application inputs and execution policy supplied by the local host.
#[derive(Clone)]
pub struct BuildRequest {
    /// Engine settings supplied by the consuming host.
    pub engine: SandboxProfile,
    /// Immutable application files, separate from node-owned platform files.
    pub application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    /// Provenance established by the trusted publisher.
    pub runtime: RuntimeVersion,
    /// Soft memory allowance when no explicit guest-memory override is supplied.
    pub memory_limit: isoplane_contracts::config::GuestMemoryBytes,
    /// Independently authorized guest memory ceiling.
    pub guest_memory_bytes: Option<isoplane_contracts::config::GuestMemoryBytes>,
    /// Structural module bounds supplied by the consuming operator.
    pub validation_limits: isoplane_contracts::config::ValidationLimits,
    /// Private initialization inputs and budgets, including deployment secrets.
    pub initialization: Initialization,
    /// The module preparation initializes.
    pub module: ModuleInput,
}

impl BuildRequest {
    /// Only portable runtime inputs can cross the baseline boundary.
    pub fn baseline(&self) -> isoplane_sandbox::wasm_sandbox::image::runtime::BaselineRequest {
        use isoplane_sandbox::wasm_sandbox::{
            api::{ModuleProfile, ModulePurpose},
            image::runtime::{BaselineRequest, RuntimeSource},
        };
        BaselineRequest {
            source: RuntimeSource {
                module: self.module.clone(),
                engine: self.engine.clone(),
                policy: ModuleProfile {
                    purpose: ModulePurpose::Baseline,
                    runtime: self.runtime.clone(),
                    memory_limit: self.memory_limit,
                    guest_memory_bytes: self.guest_memory_bytes,
                    limits: self.validation_limits,
                },
            },
            limits: self.initialization.limits(),
        }
    }

    /// Bind the prepared state to its input, runtime and the content of the
    /// files initialization can read. This input identity permits reuse of captured
    /// state; a fresh execution may draw different entropy. File times are not bound:
    /// a file set is identified by its paths and bytes.
    pub fn identity(
        &self,
    ) -> Result<isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity, postcard::Error>
    {
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.prepared-initialization.v4\0");
        hash.update(&self.initialization.digest(self.module.digest().0)?);
        hash.update(&postcard::to_allocvec(&self.memory_limit)?);
        hash.update(&postcard::to_allocvec(&self.guest_memory_bytes)?);
        hash.update(&postcard::to_allocvec(&self.validation_limits)?);
        hash.update(&self.engine.max_memory_bytes.to_le_bytes());
        hash.update(&self.engine.platform_files.content_digest());
        hash.update(&self.application_files.content_digest());
        Ok(
            isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity {
                input_hash: self.module.digest().0,
                runtime_profile: self.runtime.digest()?,
                initialization_hash: *hash.finalize().as_bytes(),
            },
        )
    }
}
