/// The read-only files every guest sees, at pre-initialisation and at
/// dispatch alike: today the trust bundle alone.
fn platform_files(
    trust: &crate::trust::GuestTrustStore,
) -> Result<
    isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    isoplane_sandbox::wasm_sandbox::FileSystemError,
> {
    isoplane_sandbox::wasm_sandbox::GuestFileSystem::new(vec![
        isoplane_sandbox::wasm_sandbox::GuestFile {
            path: crate::trust::GUEST_PATH.to_string(),
            bytes: trust.pem().into(),
            modified_ns: trust.modified_ns(),
        },
    ])
}

/// Derive a sandbox profile from the validated budgets and trust material.
pub(super) fn sandbox(
    cfg: &crate::configuration::CommandInputs,
    trust: &crate::trust::GuestTrustStore,
) -> Result<
    isoplane_sandbox::wasm_sandbox::SandboxProfile,
    isoplane_sandbox::wasm_sandbox::FileSystemError,
> {
    Ok(isoplane_sandbox::wasm_sandbox::SandboxProfile {
        perf_jitdump: cfg.engine.perf_jitdump,
        max_instances: cfg.engine.max_instances,
        total_tables: cfg.engine.total_tables,
        max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
            cfg.engine.memory_limit_mib << 20,
        ),
        guard_size_bytes: cfg.engine.guard_mib << 20,
        max_core_instance_size_bytes: cfg.engine.max_core_instance_size_bytes,
        table_elements: cfg.engine.table_elements,
        max_tables_per_module: cfg.engine.max_tables_per_module,
        compiler_stack_bytes: cfg.engine.compiler_stack_bytes,
        max_wasm_stack_bytes: cfg.engine.max_wasm_stack_bytes,
        platform_files: platform_files(trust)?,
        ..isoplane_sandbox::wasm_sandbox::SandboxProfile::default()
    })
}

pub(crate) fn initialization_network(
    cfg: &crate::configuration::CommandInputs,
    manifest: &isoplane_contracts::config::AppManifest,
    allowed_destinations: Vec<std::net::SocketAddr>,
) -> isoplane_sandbox::wasm_sandbox::image::application::PreparationNetwork {
    isoplane_sandbox::wasm_sandbox::image::application::PreparationNetwork {
        tenant: cfg.owner.clone(),
        allowlist: manifest.bindings.fetch_allowlist.clone(),
        destinations:
            isoplane_sandbox::wasm_sandbox::image::application::NetworkAuthority::Public {
                baseline: cfg.egress.clone(),
                exceptions: allowed_destinations,
            },
        limits: cfg.network,
        native_handles: cfg.host.execution.guest_resources.native_handles,
        open_connections: manifest.effective_limits().instance_open_connections,
        pending_futures: manifest.effective_limits().pending_futures_per_dispatch,
        buffered_bytes: cfg.host.execution.buffered_future_bytes,
    }
}

#[cfg(test)]
mod tests;
