/// The loader owns both certificate verification and guest-visible file metadata.
pub(super) fn sandbox(
    cfg: &super::SandboxLimits,
    memory: super::MemoryLimits,
    trust: &isoplane_local::trust::GuestTrust,
) -> isoplane_sandbox::wasm_sandbox::SandboxProfile {
    isoplane_sandbox::wasm_sandbox::SandboxProfile {
        perf_jitdump: cfg.perf_jitdump,
        max_instances: cfg.max_instances,
        total_tables: cfg.total_tables,
        max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(memory.guest.get()),
        guard_size_bytes: memory.guard_bytes,
        max_core_instance_size_bytes: cfg.max_core_instance_size_bytes,
        table_elements: cfg.table_elements,
        max_tables_per_module: cfg.max_tables_per_module,
        compiler_stack_bytes: cfg.compiler_stack_bytes,
        max_wasm_stack_bytes: cfg.max_wasm_stack_bytes,
        platform_files: trust.files(),
        ..isoplane_sandbox::wasm_sandbox::SandboxProfile::default()
    }
}

pub(crate) fn initialization_network(
    cfg: &crate::configuration::CommandInputs,
    manifest: &isoplane_contracts::config::AppManifest,
    allowed_destinations: Vec<std::net::SocketAddr>,
) -> isoplane_sandbox::wasm_sandbox::PreparationNetwork {
    isoplane_sandbox::wasm_sandbox::PreparationNetwork {
        tenant: cfg.owner.clone(),
        allowlist: manifest.bindings.fetch_allowlist.clone(),
        destinations: isoplane_sandbox::wasm_sandbox::NetworkAuthority::Public {
            baseline: cfg.egress.clone(),
            exceptions: allowed_destinations,
        },
        limits: cfg.network,
        native_handles: cfg.host.guest_resources.native_handles,
        open_connections: manifest.effective_limits().instance_open_connections,
        pending_futures: manifest.effective_limits().pending_futures_per_dispatch,
        buffered_bytes: cfg.host.buffered_future_bytes,
    }
}

#[cfg(test)]
mod tests;
