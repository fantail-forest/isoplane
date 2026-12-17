mod ingress;
pub use ingress::IngressCapacity;

use std::collections::BTreeSet;
use std::net::SocketAddr;

use isoplane_contracts::config::{AppManifest, DEFAULT_ADMIN_PORT, DEFAULT_PROXY_PORT};
use serde::{Deserialize, Serialize};

/// Preserve the operator's flat host keys while keeping operating-system
/// pressure thresholds outside the portable executor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostPolicy {
    #[serde(flatten)]
    pub execution: isoplane_execution::execution_engine::ExecutionConfig,
    pub reclamation: crate::memory_pressure::ReclamationConfig,
}

impl HostPolicy {
    fn validate(&self) -> anyhow::Result<()> {
        self.reclamation.validate()?;
        self.execution.validate()
    }
}

/// One owner's local applications, listeners, and execution policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Per-application protected local file references and exact endpoint exceptions.
    #[serde(default)]
    pub application_settings: Vec<isoplane_local::settings::ApplicationSettings>,
    #[serde(default = "default_node_name")]
    pub node: String,
    /// Explicit local owner namespace for every application.
    pub owner: String,
    #[serde(default)]
    pub proxy: ProxyListen,
    #[serde(default)]
    pub admin: AdminListen,
    #[serde(default)]
    pub apps: Vec<AppConfig>,
    /// Maximum distinct applications this node accepts, including live deployments.
    #[serde(default = "default_max_applications")]
    pub max_applications: usize,
    /// Protected local installation and prepared application artifacts.
    #[serde(default = "default_data_dir")]
    pub data_dir: std::path::PathBuf,
    #[serde(default)]
    pub engine: EngineLimits,
    /// Host execution, queue, lifecycle and per-instance resource budgets.
    #[serde(default)]
    pub host: HostPolicy,
    /// Node-wide public destination policy for initialization and execution.
    #[serde(default)]
    pub egress: isoplane_sandbox::wasm_sandbox::network::PublicDestinations,
    /// Per-instance outbound connection limits and response byte budgets.
    #[serde(default)]
    pub network: isoplane_sandbox::wasm_sandbox::network::NetworkLimits,

    /// High-water mark for each real cell's queued HTTP response bytes.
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
    pub trust: crate::trust::TrustConfig,
    /// Installed runtime location and bounded local initialization policy.
    /// Required, including `runtimes`, when applications are configured.
    #[serde(default)]
    pub preparation: Option<PreparationConfig>,
}

fn default_max_applications() -> usize {
    10_000
}

fn default_response_queue_bytes() -> usize {
    isoplane_contracts::streams::DEFAULT_RESPONSE_QUEUE_BYTES
}

/// The engine sizing a real node's cells share. The pooling allocator
/// reserves `max_instances × (max_memory + guard)` of address space up front,
/// so several nodes on one machine have to be able to say "smaller".
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineLimits {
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

impl EngineLimits {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.max_instances == 0
            || self.max_wasm_stack_bytes == 0
            || self.total_tables == Some(0)
            || self.compiler_stack_bytes == 0
            || self.table_elements == 0
            || self.max_tables_per_module == 0
            || self.max_core_instance_size_bytes == 0
        {
            return Err(ConfigError::InvalidEngine(
                "instance, compiler stack and pooling capacities must be positive".into(),
            ));
        }
        let memory = self
            .memory_limit_mib
            .checked_mul(1 << 20)
            .ok_or_else(|| ConfigError::InvalidEngine("memory_limit_mib overflows bytes".into()))?;
        isoplane_contracts::config::GuestMemoryBytes::new(memory)
            .map_err(|error| ConfigError::InvalidEngine(error.to_string()))?;
        self.guard_mib
            .checked_mul(1 << 20)
            .ok_or_else(|| ConfigError::InvalidEngine("guard_mib overflows bytes".into()))?;
        Ok(())
    }
}

impl Default for EngineLimits {
    fn default() -> Self {
        EngineLimits {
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
pub struct ProxyListen {
    /// Maximum wait for the next upload frame while an application reads the request body.
    #[serde(default = "isoplane_ingress::http_server::default_body_idle_secs")]
    pub body_idle_secs: std::num::NonZeroU32,
    /// Header and write deadlines for the public listener.
    #[serde(default)]
    pub limits: isoplane_ingress::http_server::HttpTimeouts,
    pub listen: SocketAddr,
}

impl Default for ProxyListen {
    fn default() -> Self {
        ProxyListen {
            body_idle_secs: isoplane_ingress::http_server::default_body_idle_secs(),
            limits: Default::default(),
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PROXY_PORT)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminListen {
    /// Concurrent sockets and HTTP transport deadlines for this listener.
    #[serde(default)]
    pub limits: isoplane_ingress::http_server::ListenerLimits,
    pub listen: SocketAddr,
}

impl Default for AdminListen {
    fn default() -> Self {
        AdminListen {
            limits: Default::default(),
            listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_ADMIN_PORT)),
        }
    }
}

/// Application policy and its exact expected Host names.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// Policy captured with the prepared application.
    pub manifest: AppManifest,
    /// Hostnames without schemes, paths or ports.
    pub hosts: Vec<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("invalid application settings: {0}")]
    Settings(String),
    #[error("invalid engine configuration: {0}")]
    InvalidEngine(String),
    #[error("invalid preparation configuration: {0}")]
    Preparation(String),
    #[error("owner must be a nonempty explicit local identity")]
    Owner,
    #[error("duplicate app name `{0}`")]
    DuplicateApp(String),
    #[error("{configured} configured applications exceed the host limit of {limit}")]
    ApplicationCapacity { configured: usize, limit: usize },
    #[error("invalid application routing: {0}")]
    Routing(String),
    #[error("response_queue_bytes must be positive")]
    ZeroResponseQueue,
    #[error("invalid host settings: {0}")]
    InvalidHost(String),
    #[error("invalid [network] connection limits: {0}")]
    InvalidNetwork(isoplane_sandbox::wasm_sandbox::network::ConnectionLimitsError),
    #[error(transparent)]
    Trust(#[from] crate::trust::TrustError),
}

impl NodeConfig {
    /// Parses configuration without opening settings or installation state.
    pub fn from_toml(s: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(s)?)
    }

    /// Loads local paths relative to the configuration file's directory.
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let path = path.canonicalize()?;
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("configuration has no parent directory"))?;
        let mut config = Self::from_toml(&std::fs::read_to_string(&path)?)?;
        if config.data_dir.is_relative() {
            config.data_dir = parent.join(&config.data_dir);
        }
        {
            for entry in &mut config.application_settings {
                if let Some(file) = &mut entry.configuration_file {
                    if file.is_relative() {
                        *file = parent.join(&*file);
                    }
                }
            }
            if let Some(preparation) = &mut config.preparation {
                if let Some(directory) = &mut preparation.runtimes {
                    if directory.is_relative() {
                        *directory = parent.join(&*directory);
                    }
                }
            }
        }
        if let Some(bundle) = &mut config.trust.bundle {
            if bundle.is_relative() {
                *bundle = parent.join(&*bundle);
            }
        }
        Ok(config)
    }

    /// Refuses invalid static settings before opening services or binding listeners.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.owner.trim().is_empty() {
            return Err(ConfigError::Owner);
        }
        if self.apps.len() > self.max_applications {
            return Err(ConfigError::ApplicationCapacity {
                configured: self.apps.len(),
                limit: self.max_applications,
            });
        }
        self.engine.validate()?;
        {
            isoplane_local::settings::validate(&self.application_settings)
                .map_err(|e| ConfigError::Settings(e.to_string()))?;
            for settings in &self.application_settings {
                if !self
                    .apps
                    .iter()
                    .any(|app| app.manifest.name == settings.application)
                {
                    return Err(ConfigError::Settings(format!(
                        "settings for `{}` must belong to a configured application and host owner",
                        settings.application
                    )));
                }
            }
            self.host
                .validate()
                .map_err(|e| ConfigError::InvalidHost(e.to_string()))?;
            self.connection_limits()?;
            if let Some(preparation) = &self.preparation {
                preparation
                    .validate()
                    .map_err(|e| ConfigError::Preparation(e.to_string()))?;
            }
        }
        if self.response_queue_bytes == 0 {
            return Err(ConfigError::ZeroResponseQueue);
        }
        let mut hosts = std::collections::HashMap::new();
        let mut names = BTreeSet::new();
        for app in &self.apps {
            if !names.insert(&app.manifest.name) {
                return Err(ConfigError::DuplicateApp(app.manifest.name.clone()));
            }
            if app.manifest.name.trim().is_empty() || app.hosts.is_empty() {
                return Err(ConfigError::Routing(
                    "each application needs a name and at least one host".into(),
                ));
            }
            for host in &app.hosts {
                let normalized = isoplane_local::catalog::configured_host(host)
                    .map_err(|error| ConfigError::Routing(error.to_string()))?;
                if let Some(previous) = hosts.insert(normalized, &app.manifest.name) {
                    return Err(ConfigError::Routing(format!(
                        "host `{host}` is repeated by `{previous}` and `{}`",
                        app.manifest.name
                    )));
                }
            }
            if app.manifest.memory_max_bytes() > self.engine.memory_limit_mib << 20 {
                return Err(ConfigError::InvalidEngine(format!(
                    "application `{}` exceeds engine memory_limit_mib",
                    app.manifest.name
                )));
            }
        }
        if !self.apps.is_empty()
            && self
                .preparation
                .as_ref()
                .and_then(|preparation| preparation.runtimes.as_deref())
                .is_none_or(|directory| directory.as_os_str().is_empty())
        {
            return Err(ConfigError::Preparation(
                "configured applications require preparation.runtimes to name the installed SDK runtime directory".into(),
            ));
        }
        self.trust_bundle().map(drop)
    }

    /// Validated outbound connection budgets.
    pub fn connection_limits(
        &self,
    ) -> Result<isoplane_sandbox::wasm_sandbox::network::ConnectionLimits, ConfigError> {
        isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::new(
            isoplane_sandbox::wasm_sandbox::network::ConnectionCeilings {
                in_progress: self.network.instance_pending_connections,
                open: self.network.instance_open_connections,
            },
        )
        .map_err(ConfigError::InvalidNetwork)
    }

    /// Verified guest TLS root bundle.
    pub fn trust_bundle(&self) -> Result<crate::trust::GuestTrustStore, ConfigError> {
        Ok(crate::trust::GuestTrustStore::load(&self.trust)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ownership_must_be_explicit_and_nonempty() {
        assert!(NodeConfig::from_toml("").is_err());
        NodeConfig::from_toml(r#"owner = "operator""#)
            .expect("a configuration naming only its owner")
            .validate()
            .unwrap();
        assert_eq!(
            NodeConfig::from_toml(r#"owner = " ""#)
                .expect("a configuration naming only its owner")
                .validate(),
            Err(ConfigError::Owner)
        );
    }
    #[test]
    fn a_host_refuses_more_apps_than_its_deployment_capacity() {
        let cfg = NodeConfig::from_toml(
            r#"
owner = "operator"
max_applications = 0
[[apps]]
hosts = ["api.example"]
manifest = { name = "app" }
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.validate(),
            Err(ConfigError::ApplicationCapacity {
                configured: 1,
                limit: 0
            })
        );
    }

    #[test]
    fn duplicate_normalized_hosts_fail_before_service_construction() {
        let config = NodeConfig::from_toml(
            r#"
owner = "operator"
[[apps]]
hosts = ["api.example"]
manifest = { name = "a" }
[[apps]]
hosts = ["API.example"]
manifest = { name = "b" }
"#,
        )
        .unwrap();
        assert!(matches!(config.validate(), Err(ConfigError::Routing(_))));
    }
    #[test]
    fn printed_configuration_preserves_operational_budgets() {
        let mut config = NodeConfig::from_toml(
            r#"owner = "operator"
[host]
queue_depth_per_worker=3
[host.reclamation]
reclaim_below_percent=8
recover_above_percent=17
"#,
        )
        .unwrap();
        config.network.instance_open_connections = 9;
        config.host.execution.buffered_future_bytes = 23;
        let restored = NodeConfig::from_toml(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored.host.execution.queue_depth_per_worker, 3);
        assert_eq!(restored.network.instance_open_connections, 9);
        assert_eq!(restored.host.execution.buffered_future_bytes, 23);
        assert_eq!(restored.host.reclamation.reclaim_below_percent, 8);
        assert_eq!(restored.host.reclamation.recover_above_percent, 17);
        assert!(NodeConfig::from_toml("owner='a'\n[host]\nmisspelled=4").is_err());
    }
}

/// Trusted local preparation policy; initialization still runs inside the sandbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparationConfig {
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

impl PreparationConfig {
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

impl PreparationConfig {
    pub(crate) fn limits(&self) -> isoplane_contracts::capacity::InitializationLimits {
        isoplane_contracts::capacity::InitializationLimits {
            occupancy_ms: self.initialization_occupancy_ms,
            wall_ms: self.initialization_wall_ms,
            log_bytes: self.initialization_log_bytes,
        }
    }
}

impl NodeConfig {
    pub(crate) fn inventory(
        &self,
    ) -> anyhow::Result<Option<crate::package::ApplicationPackageReader>> {
        self.preparation
            .as_ref()
            .and_then(|policy| policy.runtimes.as_deref())
            .map(crate::package::ApplicationPackageReader::load)
            .transpose()
    }
}
