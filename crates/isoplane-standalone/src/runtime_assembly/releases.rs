//! Bind each approved runtime to the actual host and application profile.
//! Restart, deployment and the offline builder must agree on this identity.
use crate::configuration::{
    ApplicationPolicy, ConfigurationError, ConfiguredRelease, FieldViolation, RuntimeInventory,
};
use isoplane_contracts::{config::AppManifest, identity::RuntimeVersion};
use isoplane_local::artifacts::ReleaseApprovals;
use isoplane_providers::artifact_manager::ReleaseAuthority;
use isoplane_sandbox::wasm_sandbox::{
    ModuleInput, ModuleProfile, ModulePurpose, RuntimeSource, WasmSandbox,
};

pub(super) fn bind(
    pin: &ConfiguredRelease,
    policy: &AppManifest,
    engine: &WasmSandbox,
    module: ModuleInput,
) -> Result<(ReleaseAuthority, RuntimeSource), ConfigurationError> {
    let runtime = RuntimeVersion::SharedRuntime {
        sdk_version: pin.sdk().to_owned(),
    };
    let source = RuntimeSource {
        module,
        engine: engine.configuration(),
        policy: ModuleProfile::for_application(runtime, policy, ModulePurpose::Baseline),
    };
    let profile = source
        .baseline_profile(engine)
        .map_err(|_| FieldViolation::Preparation("invalid runtime release profile".into()))?;
    Ok((pin.approval()?.clone().bind(profile), source))
}

/// Resolve the operator's exact SDK when there is no application package.
/// During deployment the package reader has already checked that module.
pub(super) fn installed(
    pin: &ConfiguredRelease,
    manifest: &AppManifest,
    engine: &WasmSandbox,
    inventory: &RuntimeInventory,
) -> Result<(ReleaseAuthority, RuntimeSource), ConfigurationError> {
    let bytes = inventory.module(pin)?;
    bind(pin, manifest, engine, ModuleInput::new(&bytes))
}

/// Reconstruct the approvals before opening any installed images.
pub(super) fn approvals(
    inventory: &RuntimeInventory,
    apps: &[ApplicationPolicy],
    engine: &WasmSandbox,
) -> Result<ReleaseApprovals, ConfigurationError> {
    let mut approvals = ReleaseApprovals::default();
    for app in apps {
        if let Some(pin) = &app.runtime_release {
            let (authority, _) = installed(pin, &app.manifest, engine, inventory)?;
            approvals.approve(&app.manifest, authority);
        }
    }
    Ok(approvals)
}
