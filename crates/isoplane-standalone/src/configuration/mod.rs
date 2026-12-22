//! Static validation takes a command snapshot, with no installation
//! writes, runtime inventory reads or listener effects.
mod host;
pub use host::ExecutionPolicy;
pub(crate) use host::ReclamationConfig;
/// Each supervised service receives its own child of the host stop token.
pub(crate) use tokio_util::sync::CancellationToken as StopSignal;
mod inputs;
pub use inputs::*;
mod inventory;
pub(crate) use inventory::{InstalledRuntime, InstalledSdks, RuntimeInventory, RuntimeRead};
#[cfg(test)]
pub(crate) use inventory::{IDENTITY, INVENTORY};
mod releases;
pub(crate) use releases::ConfiguredRelease;
#[cfg(any(test, feature = "test-util"))]
pub use releases::RuntimeRelease;
mod profile;
use isoplane_contracts::{
    capacity::InitializationLimits,
    config::{AppManifest, GuestMemoryBytes},
};
use isoplane_execution::execution_engine::ExecutionConfig;
use isoplane_local::settings::ValidatedSources;
use isoplane_providers::application_metadata_source::ConfiguredHosts;
use isoplane_sandbox::wasm_sandbox::{ConnectionLimits, SandboxProfile};
pub(crate) use profile::initialization_network;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Debug, thiserror::Error)]
pub enum ConfigurationError {
    #[error("reading configuration {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid configuration near line {line}")]
    Parse { line: usize },
    #[error(transparent)]
    InvalidField(#[from] FieldViolation),
    #[error("application routing conflict: {0}")]
    Conflict(String),
    #[error("invalid runtime inventory: {0}")]
    InvalidInventory(String),
    #[error(transparent)]
    Sandbox(#[from] isoplane_sandbox::wasm_sandbox::SandboxStartError),
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FieldViolation {
    #[error("invalid application settings: {0}")]
    Settings(String),
    #[error("invalid engine configuration: {0}")]
    InvalidEngine(String),
    #[error("invalid preparation configuration: {0}")]
    Preparation(String),
    #[error("owner must be a nonempty explicit local identity")]
    Owner,
    #[error("{configured} configured applications exceed the host limit of {limit}")]
    ApplicationCapacity { configured: usize, limit: usize },
    #[error("invalid application routing: {0}")]
    Routing(String),
    #[error("response_queue_bytes must be positive")]
    ZeroResponseQueue,
    #[error("invalid host settings: {0}")]
    InvalidHost(isoplane_execution::execution_engine::InvalidExecutionConfig),
    #[error("invalid host settings: memory reclamation requires reclaim_below_percent < recover_above_percent <= 100")]
    Pressure,
    #[error("invalid [network] connection limits: {0}")]
    InvalidNetwork(isoplane_sandbox::wasm_sandbox::ConnectionLimitsError),
    #[error("diagnostic connection limit exceeds semaphore capacity")]
    Diagnostics,
    #[error("invalid OTLP {0} endpoint. Supply an HTTP(S) endpoint without credentials, a query or a fragment")]
    Endpoint(&'static str),
    #[error(transparent)]
    Trust(#[from] isoplane_local::trust::TrustError),
}

/// A loaded, verified trust bundle stays pinned to one immutable input set.
pub(crate) struct ValidatedConfiguration {
    inputs: CommandInputs,
    profile: SandboxProfile,
    execution: ExecutionConfig,
    guest_memory: GuestMemoryBytes,
    connections: ConnectionLimits,
}
impl ValidatedConfiguration {
    pub(crate) fn inputs(&self) -> &CommandInputs {
        &self.inputs
    }
    pub(crate) fn execution(&self) -> &ExecutionConfig {
        &self.execution
    }
    pub(crate) fn listeners(&self) -> (&PublicListener, &DiagnosticListener) {
        (&self.inputs.proxy, &self.inputs.admin)
    }
    pub(crate) fn installation(&self) -> (&Path, &str) {
        (&self.inputs.data_dir, &self.inputs.owner)
    }
    pub(crate) fn initialization(&self) -> Option<InitializationLimits> {
        self.inputs
            .preparation
            .as_ref()
            .map(PreparationPolicy::limits)
    }
    pub(crate) fn application(&self, name: &str) -> Option<&ApplicationPolicy> {
        self.inputs
            .apps
            .iter()
            .find(|app| app.manifest.name == name)
    }
    pub(crate) fn connections(&self) -> ConnectionLimits {
        self.connections
    }
    pub(crate) fn profile(&self) -> &SandboxProfile {
        &self.profile
    }
    pub(crate) fn guest_memory(&self) -> GuestMemoryBytes {
        self.guest_memory
    }
}

pub(crate) struct ServerConfiguration;

impl ServerConfiguration {
    /// Clap resolves flags ahead of environment defaults. Parse them
    /// here so its diagnostics cannot print rejected credentials.
    pub(crate) fn serving(
        command: &crate::cli::ServeArgs,
    ) -> Result<ValidatedConfiguration, ConfigurationError> {
        fn endpoint(
            value: &std::ffi::OsStr,
            kind: &'static str,
        ) -> Result<crate::observation::OtlpEndpoint, FieldViolation> {
            value
                .to_str()
                .and_then(|text| text.parse().ok())
                .ok_or(FieldViolation::Endpoint(kind))
        }
        let mut inputs = Self::load(&command.config)?;
        if let Some(value) = &command.otlp_logs_endpoint {
            inputs.otlp_logs_endpoint = Some(endpoint(value, "logs")?)
        }
        if let Some(value) = &command.otlp_traces_endpoint {
            inputs.otlp_traces_endpoint = Some(endpoint(value, "traces")?)
        }
        Self::validate(inputs)
    }
    /// Loads local paths relative to the configuration file's directory.
    pub(crate) fn load(path: &Path) -> Result<CommandInputs, ConfigurationError> {
        let path = path
            .canonicalize()
            .map_err(|source| ConfigurationError::Read {
                path: path.to_owned(),
                source,
            })?;
        let parent = path.parent().ok_or(ConfigurationError::Parse { line: 1 })?;
        let text = std::fs::read_to_string(&path).map_err(|source| ConfigurationError::Read {
            path: path.clone(),
            source,
        })?;
        let mut config = CommandInputs::from_toml(&text)?;
        let resolve = |value: &mut PathBuf| {
            if value.is_relative() {
                *value = parent.join(&*value);
            }
        };
        resolve(&mut config.data_dir);
        for entry in &mut config.application_settings {
            if let Some(file) = &mut entry.configuration_file {
                resolve(file);
            }
        }
        if let Some(directory) = config
            .preparation
            .as_mut()
            .and_then(|p| p.runtimes.as_mut())
        {
            // An empty setting cannot stand in for the configuration directory.
            if !directory.as_os_str().is_empty() {
                resolve(directory);
            }
        }
        if let Some(bundle) = &mut config.trust.bundle {
            resolve(bundle);
        }
        Ok(config)
    }

    pub(crate) fn validate(
        inputs: CommandInputs,
    ) -> Result<ValidatedConfiguration, ConfigurationError> {
        Self::validate_with_sources(inputs, |_| ()).map(|(verified, ())| verified)
    }

    /// Only the deployment command binds source declarations to an
    /// installation. Run that binding once, after all static checks pass.
    pub(crate) fn validate_with_sources<T>(
        inputs: CommandInputs,
        bind: impl FnOnce(ValidatedSources<'_>) -> T,
    ) -> Result<(ValidatedConfiguration, T), ConfigurationError> {
        if inputs.owner.trim().is_empty() {
            return Err(FieldViolation::Owner.into());
        }
        if inputs.apps.len() > inputs.max_applications {
            return Err(FieldViolation::ApplicationCapacity {
                configured: inputs.apps.len(),
                limit: inputs.max_applications,
            }
            .into());
        }
        let memory = inputs.engine.validate()?;
        let sources = Self::settings(&inputs)?;
        let (execution, connections) = Self::host_limits(&inputs)?;

        let mut routes = ApplicationRoutes::default();
        for app in &inputs.apps {
            routes.insert(&app.manifest, &app.hosts, memory.guest)?;
            if let Some(pin) = &app.runtime_release {
                pin.approval()?;
            } else if !cfg!(feature = "local-build") {
                return Err(FieldViolation::Preparation(format!(
                    "application `{}` requires apps.runtime_release because this host was built without local-build",
                    app.manifest.name
                )).into());
            }
        }
        if !inputs.apps.is_empty()
            && inputs
                .preparation
                .as_ref()
                .and_then(|preparation| preparation.runtimes.as_deref())
                .is_none_or(|directory| directory.as_os_str().is_empty())
        {
            return Err(FieldViolation::Preparation(
                "configured applications require preparation.runtimes to name the installed SDK runtime directory".into(),
            ).into());
        }

        let trust = isoplane_local::trust::GuestTrustStore::load(inputs.trust.inputs())
            .map_err(FieldViolation::Trust)?;
        let profile = profile::sandbox(&inputs.engine, memory, &trust);
        let bound = bind(sources);
        Ok((
            ValidatedConfiguration {
                inputs,
                profile,
                execution,
                guest_memory: memory.guest,
                connections,
            },
            bound,
        ))
    }

    pub(crate) fn inventory(
        config: &ValidatedConfiguration,
    ) -> Result<Option<RuntimeInventory>, ConfigurationError> {
        config
            .inputs
            .preparation
            .as_ref()
            .and_then(|p| p.runtimes.as_deref())
            .map(RuntimeInventory::load)
            .transpose()
    }

    fn settings(config: &CommandInputs) -> Result<ValidatedSources<'_>, FieldViolation> {
        let sources = ValidatedSources::new(&config.owner, &config.application_settings)
            .map_err(|e| FieldViolation::Settings(e.to_string()))?;
        for settings in &config.application_settings {
            if !config
                .apps
                .iter()
                .any(|app| app.manifest.name == settings.application)
            {
                return Err(FieldViolation::Settings(format!(
                    "settings for `{}` must belong to a configured application and host owner",
                    settings.application
                )));
            }
        }
        Ok(sources)
    }

    fn host_limits(
        config: &CommandInputs,
    ) -> Result<(ExecutionConfig, ConnectionLimits), FieldViolation> {
        let mut execution = config.host.validate()?;
        let connections = config.connection_limits()?;
        if let Some(preparation) = &config.preparation {
            preparation
                .validate()
                .map_err(|e| FieldViolation::Preparation(e.to_string()))?;
        }
        if config.response_queue_bytes == 0 {
            return Err(FieldViolation::ZeroResponseQueue);
        }

        if config.admin.limits.max_connections.get() > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(FieldViolation::Diagnostics);
        }
        execution.response_queue_bytes = config.response_queue_bytes;
        Ok((execution, connections))
    }

    /// Live activation has a single receipt. The installation owns conflicts
    /// against previously selected applications.
    pub(crate) fn activation(
        manifest: &AppManifest,
        hosts: &ConfiguredHosts,
        memory_ceiling: GuestMemoryBytes,
    ) -> Result<(), ConfigurationError> {
        ApplicationRoutes::default().insert(manifest, hosts, memory_ceiling)
    }
}

#[derive(Default)]
struct ApplicationRoutes<'a> {
    names: HashSet<&'a str>,
    hosts: HashMap<&'a str, &'a str>,
}

impl<'a> ApplicationRoutes<'a> {
    fn insert(
        &mut self,
        manifest: &'a AppManifest,
        routes: &'a ConfiguredHosts,
        memory_ceiling: GuestMemoryBytes,
    ) -> Result<(), ConfigurationError> {
        if !self.names.insert(&manifest.name) {
            return Err(ConfigurationError::Conflict(format!(
                "duplicate app name {}",
                manifest.name
            )));
        }
        if manifest.name.trim().is_empty() || routes.entries().len() == 0 {
            return Err(FieldViolation::Routing(
                "each application needs a name and at least one host".into(),
            )
            .into());
        }
        for name in routes.entries() {
            let host = name.map_err(|host| {
                FieldViolation::Routing(format!(
                    "invalid host {host:?}, supply a hostname without a scheme, path or port"
                ))
            })?;
            if let Some(previous) = self.hosts.insert(host, &manifest.name) {
                return Err(ConfigurationError::Conflict(format!(
                    "host `{host}` is repeated by `{previous}` and `{}`",
                    manifest.name
                )));
            }
        }
        if manifest.memory_max_bytes() > memory_ceiling.get() {
            return Err(FieldViolation::InvalidEngine(format!(
                "application `{}` exceeds engine memory_limit_mib",
                manifest.name
            ))
            .into());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
