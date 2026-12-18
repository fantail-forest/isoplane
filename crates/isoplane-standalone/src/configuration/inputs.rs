use super::FieldViolation;
use std::net::SocketAddr;

use isoplane_contracts::config::{AppManifest, DEFAULT_ADMIN_PORT, DEFAULT_PROXY_PORT};
use isoplane_execution::execution_engine::ExecutionConfig;
use serde::{Deserialize, Serialize};

/// Preserve the operator's flat host keys while keeping operating-system
/// pressure thresholds outside the portable executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "HostOverrides")]
pub struct ExecutionPolicy {
    #[serde(flatten)]
    pub execution: ExecutionConfig,
    pub reclamation: crate::memory_pressure::ReclamationConfig,
}

// Omission takes the process default. An explicit zero must reach validation.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HostOverrides {
    exec_threads: Option<usize>,
    reactor_threads: Option<usize>,
    reclamation: crate::memory_pressure::ReclamationConfig,
    #[serde(flatten)]
    execution: ExecutionConfig,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        HostOverrides::default().into()
    }
}

impl From<HostOverrides> for ExecutionPolicy {
    fn from(input: HostOverrides) -> Self {
        let defaults = crate::ingress_capacity::IngressCapacityPolicy::workers();
        Self {
            execution: ExecutionConfig {
                exec_threads: input.exec_threads.unwrap_or(defaults.execution),
                reactor_threads: input.reactor_threads.unwrap_or(defaults.reactor),
                ..input.execution
            },
            reclamation: input.reclamation,
        }
    }
}

impl ExecutionPolicy {
    pub(super) fn validate(&self) -> Result<(), FieldViolation> {
        self.reclamation
            .validate()
            .map_err(FieldViolation::Pressure)?;
        self.execution
            .validate()
            .map_err(FieldViolation::InvalidHost)
    }
}

/// One owner's local applications, listeners, and execution policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandInputs {
    /// Per-application protected local file references and exact endpoint exceptions.
    #[serde(default)]
    pub application_settings: Vec<isoplane_local::settings::ApplicationSettings>,
    #[serde(default = "default_node_name")]
    pub node: String,
    /// Explicit local owner namespace for every application.
    pub owner: String,
    #[serde(default)]
    pub proxy: PublicListener,
    #[serde(default)]
    pub admin: DiagnosticListener,
    #[serde(default)]
    pub apps: Vec<ApplicationPolicy>,
    /// Maximum distinct applications this node accepts, including live deployments.
    #[serde(default = "default_max_applications")]
    pub max_applications: usize,
    /// Protected local installation and prepared application artifacts.
    #[serde(default = "default_data_dir")]
    pub data_dir: std::path::PathBuf,
    #[serde(default)]
    pub engine: SandboxLimits,
    /// Host execution, queue, lifecycle and per-instance resource budgets.
    #[serde(default)]
    pub host: ExecutionPolicy,
    /// Node-wide public destination policy for initialization and execution.
    #[serde(default)]
    pub egress: isoplane_sandbox::wasm_sandbox::PublicDestinations,
    /// Per-instance outbound connection limits and response byte budgets.
    #[serde(default)]
    pub network: isoplane_sandbox::wasm_sandbox::NetworkLimits,

    /// High-water mark for an invocation's queued HTTP response bytes.
    #[serde(default = "default_response_queue_bytes")]
    pub response_queue_bytes: usize,
    /// Full OTLP HTTP/protobuf endpoint for structured dispatch events. Unset disables export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otlp_logs_endpoint: Option<crate::observation::OtlpEndpoint>,
    /// Full OTLP HTTP/protobuf endpoint for lifecycle spans. Unset disables trace export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otlp_traces_endpoint: Option<crate::observation::OtlpEndpoint>,
    /// Per-process limits; incomplete and over-limit traces are discarded in full.
    #[serde(default)]
    pub trace_limits: crate::observation::TraceLimits,
    /// The public TLS root bundle guests read at
    /// `/etc/ssl/certs/ca-certificates.crt`.
    #[serde(default)]
    pub trust: TrustPolicy,
    /// Installed runtime location and bounded local initialization policy.
    /// Required, including `runtimes`, when applications are configured.
    #[serde(default)]
    pub preparation: Option<PreparationPolicy>,
}

fn default_max_applications() -> usize {
    10_000
}

fn default_response_queue_bytes() -> usize {
    isoplane_contracts::streams::DEFAULT_RESPONSE_QUEUE_BYTES
}

/// Process-wide sandbox limits. The pooling allocator reserves
/// `max_instances × (max_memory + guard)` of address space up front.
/// Operators can reduce this reservation when several servers share a host.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxLimits {
    /// Emit Linux perf jitdump records in the process working directory.
    #[serde(default)]
    pub perf_jitdump: bool,
    /// Ceiling on concurrently resident instances per engine.
    #[serde(default = "default_max_instances")]
    pub max_instances: u32,
    /// Aggregate pooled table slots; omission follows the instance count.
    #[serde(default)]
    pub total_tables: Option<u32>,
    /// The largest application memory limit this node serves. An instance may
    /// grow a quarter past its limit before the host stops it, so each engine
    /// slot is sized for that ceiling.
    #[serde(default = "default_memory_limit_mib")]
    pub memory_limit_mib: u64,
    /// The guard region after each memory, which lets Cranelift elide
    /// bounds checks. Address space, not memory.
    #[serde(default = "default_guard_mib")]
    pub guard_mib: u64,
    /// Maximum metadata bytes retained by one pooled core instance.
    #[serde(default = "default_core_instance_bytes")]
    pub max_core_instance_size_bytes: usize,
    /// Maximum elements in each guest function table.
    #[serde(default = "default_table_elements")]
    pub table_elements: usize,
    /// Maximum function tables declared by one guest module.
    #[serde(default = "default_tables_per_module")]
    pub max_tables_per_module: u32,
    /// Native stack bytes reserved per compiler worker.
    #[serde(default = "default_compiler_stack_bytes")]
    pub compiler_stack_bytes: usize,
    /// Maximum native stack bytes consumed by one slice.
    #[serde(default = "default_wasm_stack_bytes")]
    pub max_wasm_stack_bytes: usize,
}

fn default_wasm_stack_bytes() -> usize {
    isoplane_contracts::config::DEFAULT_WASM_STACK_BYTES
}
fn default_compiler_stack_bytes() -> usize {
    isoplane_contracts::config::DEFAULT_COMPILER_STACK_BYTES
}
fn default_core_instance_bytes() -> usize {
    isoplane_contracts::config::DEFAULT_CORE_INSTANCE_SIZE_BYTES
}
fn default_table_elements() -> usize {
    isoplane_contracts::config::DEFAULT_TABLE_ELEMENTS
}
fn default_tables_per_module() -> u32 {
    isoplane_contracts::config::DEFAULT_TABLES_PER_MODULE
}
fn default_max_instances() -> u32 {
    isoplane_contracts::config::DEFAULT_MAX_INSTANCES
}
fn default_memory_limit_mib() -> u64 {
    isoplane_contracts::config::GuestMemoryBytes::default().get() >> 20
}
fn default_guard_mib() -> u64 {
    isoplane_contracts::config::DEFAULT_MEMORY_GUARD_BYTES >> 20
}

impl SandboxLimits {
    pub(super) fn validate(&self) -> Result<(), FieldViolation> {
        if self.max_instances == 0
            || self.max_wasm_stack_bytes == 0
            || self.total_tables == Some(0)
            || self.compiler_stack_bytes == 0
            || self.table_elements == 0
            || self.max_tables_per_module == 0
            || self.max_core_instance_size_bytes == 0
        {
            return Err(FieldViolation::InvalidEngine(
                "instance, compiler stack and pooling capacities must be positive".into(),
            ));
        }
        let memory = self.memory_limit_mib.checked_mul(1 << 20).ok_or_else(|| {
            FieldViolation::InvalidEngine("memory_limit_mib overflows bytes".into())
        })?;
        isoplane_contracts::config::GuestMemoryBytes::new(memory)
            .map_err(|error| FieldViolation::InvalidEngine(error.to_string()))?;
        self.guard_mib
            .checked_mul(1 << 20)
            .ok_or_else(|| FieldViolation::InvalidEngine("guard_mib overflows bytes".into()))?;
        Ok(())
    }
}

impl Default for SandboxLimits {
    fn default() -> Self {
        SandboxLimits {
            perf_jitdump: false,
            max_instances: default_max_instances(),
            total_tables: None,
            memory_limit_mib: default_memory_limit_mib(),
            guard_mib: default_guard_mib(),
            max_core_instance_size_bytes: default_core_instance_bytes(),
            table_elements: default_table_elements(),
            max_tables_per_module: default_tables_per_module(),
            compiler_stack_bytes: default_compiler_stack_bytes(),
            max_wasm_stack_bytes: default_wasm_stack_bytes(),
        }
    }
}

fn default_data_dir() -> std::path::PathBuf {
    std::path::PathBuf::from("./isoplaned-data")
}

fn default_node_name() -> String {
    "isoplaned-0".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicListener {
    /// Maximum wait for the next upload frame while an application reads the request body.
    #[serde(default = "isoplane_ingress::http_server::default_body_idle_secs")]
    pub body_idle_secs: std::num::NonZeroU32,
    /// Percentage of the descriptor budget remaining after diagnostics.
    #[serde(default = "default_share", skip_serializing_if = "is_default_share")]
    pub descriptor_share_percent: u8,
    /// Header and write deadlines for the public listener.
    #[serde(default)]
    pub limits: isoplane_ingress::http_server::HttpTimeouts,
    pub listen: SocketAddr,
}

impl Default for PublicListener {
    fn default() -> Self {
        PublicListener {
            descriptor_share_percent: default_share(),
            body_idle_secs: isoplane_ingress::http_server::default_body_idle_secs(),
            limits: Default::default(),
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PROXY_PORT)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticListener {
    /// Concurrent sockets and HTTP transport deadlines for this listener.
    #[serde(default)]
    pub limits: isoplane_ingress::http_server::ListenerLimits,
    pub listen: SocketAddr,
}

impl Default for DiagnosticListener {
    fn default() -> Self {
        DiagnosticListener {
            limits: Default::default(),
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_ADMIN_PORT)),
        }
    }
}

/// Application policy and its exact expected Host names.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationPolicy {
    /// Pin this application's shared runtime to an independently signed
    /// release. Omitting the pin permits local SDK compilation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_release: Option<super::RuntimeRelease>,
    /// Policy captured with the prepared application.
    pub manifest: AppManifest,
    /// Hostnames without schemes, paths or ports.
    pub hosts: Vec<String>,
}

fn default_share() -> u8 {
    50
}
fn is_default_share(percent: &u8) -> bool {
    *percent == default_share()
}

impl CommandInputs {
    /// Decode only the operator schema. Avoid including raw input lines in diagnostics.
    pub fn from_toml(source: &str) -> Result<Self, super::ConfigurationError> {
        toml::from_str(source).map_err(|error| {
            let byte = error.span().map_or(0, |s| s.start.min(source.len()));
            let line = 1 + source.as_bytes()[..byte]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
            super::ConfigurationError::Parse { line }
        })
    }
    /// Validated outbound connection budgets.
    pub fn connection_limits(
        &self,
    ) -> Result<isoplane_sandbox::wasm_sandbox::ConnectionLimits, FieldViolation> {
        isoplane_sandbox::wasm_sandbox::ConnectionLimits::new(
            isoplane_sandbox::wasm_sandbox::ConnectionCeilings {
                in_progress: self.network.instance_pending_connections,
                open: self.network.instance_open_connections,
            },
        )
        .map_err(FieldViolation::InvalidNetwork)
    }
}

/// Trusted local preparation policy; initialization still runs inside the sandbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparationPolicy {
    /// Initialization occupancy budget.
    #[serde(default = "default_occupancy_ms")]
    pub initialization_occupancy_ms: u32,
    /// Total initialization wall deadline, including waits.
    #[serde(default = "default_wall_ms")]
    pub initialization_wall_ms: u32,
    /// Maximum retained successful initialization log bytes.
    #[serde(default = "default_log_bytes")]
    pub initialization_log_bytes: usize,
    /// The shared runtimes installed with this node, one directory per SDK
    /// release beside the `inventory.json` listing them. Application packages
    /// are prepared and restored only with this inventory. Required when the
    /// host configures any applications; static validation does not read its files.
    #[serde(default)]
    pub runtimes: Option<std::path::PathBuf>,
}

impl PreparationPolicy {
    /// Refuse invalid static limits and unsupported profile declarations before starting services.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.initialization_occupancy_ms > 0
                && self.initialization_wall_ms > 0
                && self.initialization_log_bytes > 0,
            "preparation initialization limits must be positive"
        );
        Ok(())
    }
}

fn default_occupancy_ms() -> u32 {
    isoplane_contracts::capacity::InitializationLimits::default().occupancy_ms
}
fn default_wall_ms() -> u32 {
    isoplane_contracts::capacity::InitializationLimits::default().wall_ms
}
fn default_log_bytes() -> usize {
    isoplane_contracts::capacity::InitializationLimits::default().log_bytes
}

impl PreparationPolicy {
    pub(crate) fn limits(&self) -> isoplane_contracts::capacity::InitializationLimits {
        isoplane_contracts::capacity::InitializationLimits {
            occupancy_ms: self.initialization_occupancy_ms,
            wall_ms: self.initialization_wall_ms,
            log_bytes: self.initialization_log_bytes,
        }
    }
}

/// The `[trust]` section of `isoplaned.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustPolicy {
    /// A PEM bundle served instead of the one shipped with the build.
    /// `sha256` is required with it. A manifest written by
    /// `trust/ingest-bundle.sh` beside it, named `<stem>.manifest.json`,
    /// supplies the time guests see on the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<std::path::PathBuf>,
    /// Hex SHA-256 the operator bundle must hash to. Ignored for the
    /// shipped bundle, whose manifest carries its hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl TrustPolicy {
    pub(super) fn inputs(&self) -> isoplane_local::trust::TrustInputs {
        isoplane_local::trust::TrustInputs::Standalone {
            bundle: self.bundle.clone(),
            sha256: self.sha256.clone(),
        }
    }
}
