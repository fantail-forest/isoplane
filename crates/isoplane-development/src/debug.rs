//! A debugger can authorize a single raw dispatch at a time. All native
//! compilation and store access stays with the compiler and the sandbox.
use crate::runtime_cache::profile;
use isoplane_contracts::{
    config::AppManifest,
    guest::filesystem::DEBUG_AGENT_PATH,
    identity::{RegistrationTarget, RuntimeVersion},
    lifecycle::LifecycleError,
};
use isoplane_execution::execution_engine::{DebugRegistration, ExecutionEngine};
use isoplane_providers::application_secret_source::SettingsSnapshot;
use isoplane_runtime_build::{
    baseline::{BaselineBuildError, BaselinePreparation},
    compilation_cache::{CompilationCache, ProjectCompiler},
    runtime_validation::BuildProfile,
};
use isoplane_sandbox::wasm_sandbox::{
    api::{DebugCapability, DebugFault, DebugModule, ModuleInput, ModuleProfile, ModulePurpose},
    GuestFile, GuestFileSystem, WasmSandbox,
};
use parking_lot::Mutex;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DebugError {
    #[error("the debugger endpoint must be the session-owned 127.0.0.1 address with a bound port")]
    InvalidEndpoint,
    #[error("the project cannot run under this debugger")]
    Unsupported,
    #[error("a debug request or replacement is already active")]
    Busy,
    #[error("debug preparation failed: {0:#}")]
    Preparation(#[source] anyhow::Error),
    #[error("the debug session stopped")]
    Stopped,
}

pub(crate) struct DebugRequest {
    pub(crate) endpoint: SocketAddr,
    pub(crate) owner: String,
    pub(crate) policy: AppManifest,
    pub(crate) settings: SettingsSnapshot,
    pub(crate) runtime: RuntimeVersion,
    pub(crate) platform: GuestFileSystem,
    pub(crate) files: GuestFileSystem,
    pub(crate) module: ModuleInput,
    pub(crate) cache: CompilationCache<ProjectCompiler>,
    pub(crate) stop: CancellationToken,
}

pub(crate) struct DebugSession {
    capability: DebugCapability,
    module: DebugModule,
    endpoint: SocketAddr,
}

impl DebugSession {
    pub(crate) fn validate(endpoint: SocketAddr) -> Result<(), DebugError> {
        if endpoint.ip() != Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
            return Err(DebugError::InvalidEndpoint);
        }
        Ok(())
    }

    pub(crate) async fn attach(request: DebugRequest) -> Result<Self, DebugError> {
        Self::validate(request.endpoint)?;
        if request.stop.is_cancelled() {
            return Err(DebugError::Stopped);
        }
        let stop = request.stop.clone();
        let compiler = tokio::task::spawn_blocking(move || Self::compile(request));
        tokio::select! {
            biased;
            ()=stop.cancelled()=>Err(DebugError::Stopped),
            result=compiler=>result.map_err(|error|DebugError::Preparation(error.into()))?,
        }
    }

    fn compile(request: DebugRequest) -> Result<Self, DebugError> {
        let DebugRequest {
            endpoint,
            owner,
            policy,
            settings,
            runtime,
            platform,
            files,
            module,
            cache,
            stop,
        } = request;
        let capability = DebugCapability::for_session(endpoint, owner, policy.clone(), settings)
            .map_err(|error| match error {
                DebugFault::Endpoint => DebugError::InvalidEndpoint,
                _ => DebugError::Unsupported,
            })?;
        let address = GuestFile {
            path: DEBUG_AGENT_PATH.into(),
            bytes: endpoint.to_string().into_bytes().into(),
            modified_ns: 0,
        };
        let platform = GuestFileSystem::new(vec![address])
            .and_then(|agent| platform.merge(&agent))
            .and_then(|platform| platform.merge(&files))
            .map_err(|error| DebugError::Preparation(error.into()))?;
        let engine =
            WasmSandbox::new(profile(&policy, platform)).map_err(DebugError::Preparation)?;
        let build = BuildProfile {
            engine: Arc::new(engine),
            module: ModuleProfile {
                purpose: ModulePurpose::Debug,
                runtime,
                memory_limit: policy.memory_limit(),
                guest_memory_bytes: policy.guest_memory_bytes,
                limits: policy.validation_limits,
            },
        };
        if stop.is_cancelled() {
            return Err(DebugError::Stopped);
        }
        let output = BaselinePreparation::new(&cache)
            .debug(build, module)
            .map_err(|error| match error {
                BaselineBuildError::Cancelled => DebugError::Stopped,
                other => DebugError::Preparation(other.into()),
            })?;
        tracing::info!(
            compiled = output.compilation.compiled(),
            "local debug runtime compilation ready"
        );
        Ok(Self {
            capability,
            module: output.module,
            endpoint,
        })
    }

    pub(crate) fn register(
        self,
        engine: &ExecutionEngine,
        changed: Arc<Notify>,
    ) -> Result<Arc<ActiveDebug>, DebugError> {
        let registration = engine
            .register_debug(self.capability, self.module)
            .map_err(|error| match error {
                LifecycleError::Stopped => DebugError::Stopped,
                LifecycleError::Denied | LifecycleError::Incompatible => DebugError::Unsupported,
                other => DebugError::Preparation(other.into()),
            })?;
        Ok(Arc::new(ActiveDebug {
            endpoint: self.endpoint,
            registration,
            gate: DebugGate::new(changed),
        }))
    }
}

pub(crate) struct ActiveDebug {
    endpoint: SocketAddr,
    registration: DebugRegistration,
    gate: Arc<DebugGate>,
}

impl ActiveDebug {
    pub(crate) fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
    pub(crate) fn target(&self) -> RegistrationTarget {
        self.registration.target().clone()
    }
    pub(crate) fn pause(&self) {
        self.gate.pause()
    }
    pub(crate) fn resume(&self) {
        self.gate.resume()
    }
    pub(crate) fn active(&self) -> bool {
        self.gate.active()
    }
    pub(crate) fn stop(&self) {
        self.pause();
        self.registration.stop();
    }
    pub(crate) fn lease(&self) -> Result<Arc<dyn Send + Sync>, DebugError> {
        self.gate.enter()
    }
}

enum Turns {
    Ready,
    Serving,
    Paused,
    Draining,
}

/// Pausing closes the entry race before the session tests for idle.
/// Detach may prepare while a request is active. A failed preparation
/// resumes the same guest, including a request still running.
struct DebugGate {
    state: Mutex<Turns>,
    changed: Arc<Notify>,
}

impl DebugGate {
    fn new(changed: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(Turns::Ready),
            changed,
        })
    }
    fn pause(&self) {
        let mut state = self.state.lock();
        *state = match *state {
            Turns::Serving | Turns::Draining => Turns::Draining,
            Turns::Ready | Turns::Paused => Turns::Paused,
        }
    }
    fn resume(&self) {
        let mut state = self.state.lock();
        *state = match *state {
            Turns::Serving | Turns::Draining => Turns::Serving,
            Turns::Ready | Turns::Paused => Turns::Ready,
        }
    }
    fn active(&self) -> bool {
        matches!(*self.state.lock(), Turns::Serving | Turns::Draining)
    }
    fn enter(self: &Arc<Self>) -> Result<Arc<dyn Send + Sync>, DebugError> {
        let mut state = self.state.lock();
        if !matches!(*state, Turns::Ready) {
            return Err(DebugError::Busy);
        }
        *state = Turns::Serving;
        Ok(Arc::new(DebugTurn(self.clone())))
    }
}

struct DebugTurn(Arc<DebugGate>);

impl Drop for DebugTurn {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        *state = match *state {
            Turns::Serving => Turns::Ready,
            Turns::Draining => Turns::Paused,
            _ => unreachable!("debug turn ended twice"),
        };
        self.0.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn debugger_peer_configuration_requires_a_bound_ipv4_loopback_endpoint() {
        for rejected in [
            "127.0.0.1:0",
            "0.0.0.0:12345",
            "8.8.8.8:12345",
            "[::1]:12345",
        ] {
            assert!(matches!(
                DebugSession::validate(rejected.parse().unwrap()),
                Err(DebugError::InvalidEndpoint)
            ));
        }
    }

    #[tokio::test]
    async fn replacement_excludes_new_entries_and_waits_for_work_and_delivery() {
        let changed = Arc::new(Notify::new());
        let gate = DebugGate::new(changed.clone());
        let work = gate.enter().unwrap();
        let delivery = work.clone();
        assert!(matches!(gate.enter(), Err(DebugError::Busy)));
        gate.pause();
        drop(work);
        assert!(gate.active());
        drop(delivery);
        tokio::time::timeout(std::time::Duration::from_secs(1), changed.notified())
            .await
            .unwrap();
        assert!(!gate.active());
        assert!(matches!(gate.enter(), Err(DebugError::Busy)));
        gate.resume();
        let request = gate.enter().unwrap();
        gate.pause();
        gate.resume();
        assert!(matches!(gate.enter(), Err(DebugError::Busy)));
        drop(request);
        assert!(gate.enter().is_ok());
    }
}
