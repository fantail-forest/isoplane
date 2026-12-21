//! A debugger can authorize a single raw dispatch at a time. All native
//! compilation and store access stays with the compiler and the sandbox.
use isoplane_contracts::{
    config::AppManifest,
    guest::filesystem::DEBUG_AGENT_PATH,
    identity::{RegistrationTarget, RuntimeVersion, SettingsSnapshot},
    lifecycle::LifecycleError,
};
use isoplane_execution::execution_engine::{DebugRegistration, ExecutionEngine};
use isoplane_runtime_build::baseline::BaselineBuildError;
use isoplane_sandbox::wasm_sandbox::{
    DebugCapability, DebugFault, DebugModule, FileSystemError, GuestFile, GuestFiles,
    ModuleProfile, ModulePurpose, SandboxProfile, SandboxStartError, WasmSandbox,
};
use parking_lot::Mutex;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Weak},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DebugError {
    #[error("the debugger endpoint must be the session-owned 127.0.0.1 address with a bound port")]
    InvalidEndpoint,
    #[error("the project cannot run under this debugger")]
    Unsupported,
    #[error("debug preparation failed: {0:#}")]
    Preparation(#[from] DebugPreparation),
    #[error("the debug session stopped")]
    Stopped,
}

/// Keep preparation failures distinct until the session renders its event.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DebugPreparation {
    #[error(transparent)]
    Files(#[from] FileSystemError),
    #[error(transparent)]
    Sandbox(#[from] SandboxStartError),
    #[error(transparent)]
    Compilation(#[from] BaselineBuildError),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Registration(#[from] LifecycleError),
}

/// The project binds the portable bytes and its own compiler before
/// attachment. The debugger supplies the single-use store profile.
pub(crate) type DebugBuild = Box<
    dyn FnOnce(Arc<WasmSandbox>, ModuleProfile) -> Result<DebugModule, BaselineBuildError> + Send,
>;

pub(crate) struct DebugRequest {
    pub(crate) endpoint: SocketAddr,
    pub(crate) owner: String,
    pub(crate) policy: AppManifest,
    pub(crate) settings: SettingsSnapshot,
    pub(crate) runtime: RuntimeVersion,
    pub(crate) profile: SandboxProfile,
    pub(crate) files: GuestFiles,
    pub(crate) build: DebugBuild,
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
            result=compiler=>result.map_err(DebugPreparation::from)?,
        }
    }

    fn compile(request: DebugRequest) -> Result<Self, DebugError> {
        let DebugRequest {
            endpoint,
            owner,
            policy,
            settings,
            runtime,
            mut profile,
            files,
            build,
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
        profile.platform_files = GuestFiles::new(vec![address])
            .and_then(|agent| profile.platform_files.merge(&agent))
            .and_then(|platform| platform.merge(&files))
            .map_err(DebugPreparation::from)?;
        let sandbox = WasmSandbox::new(profile).map_err(DebugPreparation::from)?;
        let module = ModuleProfile::for_application(runtime, &policy, ModulePurpose::Debug);
        if stop.is_cancelled() {
            return Err(DebugError::Stopped);
        }
        let module = build(Arc::new(sandbox), module).map_err(|cause| match cause {
            BaselineBuildError::Cancelled => DebugError::Stopped,
            other => DebugError::Preparation(other.into()),
        })?;
        if stop.is_cancelled() {
            return Err(DebugError::Stopped);
        }
        Ok(Self {
            capability,
            module,
            endpoint,
        })
    }

    pub(crate) fn register(
        self,
        engine: &ExecutionEngine,
        on_idle: impl Fn() + Send + Sync + 'static,
    ) -> Result<ActiveDebug, DebugError> {
        let registration = engine
            .register_debug(self.capability, self.module)
            .map_err(|error| match error {
                LifecycleError::Stopped => DebugError::Stopped,
                LifecycleError::Denied | LifecycleError::Incompatible => DebugError::Unsupported,
                other => DebugError::Preparation(other.into()),
            })?;
        Ok(ActiveDebug {
            endpoint: self.endpoint,
            registration: Arc::new(registration),
            gate: DebugGate::new(on_idle),
        })
    }
}

/// Owned by the active revision alone. Ending the revision interrupts the
/// debugger and retires its registration even if a route snapshot survives.
pub(crate) struct ActiveDebug {
    endpoint: SocketAddr,
    registration: Arc<DebugRegistration>,
    gate: Arc<DebugGate>,
}

impl ActiveDebug {
    pub(crate) fn target(&self) -> RegistrationTarget {
        self.registration.target().clone()
    }

    pub(crate) fn control(&self) -> DebugControl {
        DebugControl {
            endpoint: self.endpoint,
            gate: self.gate.clone(),
            interrupt: Arc::downgrade(&self.registration),
        }
    }

    /// An old listener can keep only the gate. Acquiring a turn cannot
    /// extend the lifetime of the registration itself.
    pub(crate) fn admission(
        &self,
    ) -> impl Fn() -> Option<Arc<dyn Send + Sync>> + Send + Sync + 'static {
        let gate = self.gate.clone();
        move || gate.try_enter()
    }
}

impl Drop for ActiveDebug {
    fn drop(&mut self) {
        self.gate.pause();
    }
}

/// The change queue can pause entry and interrupt an attached debugger.
/// It cannot issue a request, publish a route or retain guest state.
pub(crate) struct DebugControl {
    endpoint: SocketAddr,
    gate: Arc<DebugGate>,
    interrupt: Weak<DebugRegistration>,
}

impl DebugControl {
    pub(crate) fn endpoint(&self) -> SocketAddr {
        self.endpoint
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
        if let Some(registration) = self.interrupt.upgrade() {
            registration.stop();
        }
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
    on_idle: Box<dyn Fn() + Send + Sync>,
}

impl DebugGate {
    fn new(on_idle: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(Turns::Ready),
            on_idle: Box::new(on_idle),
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
    fn try_enter(self: &Arc<Self>) -> Option<Arc<dyn Send + Sync>> {
        let mut state = self.state.lock();
        if !matches!(*state, Turns::Ready) {
            return None;
        }
        *state = Turns::Serving;
        Some(Arc::new(DebugTurn(self.clone())))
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
        drop(state);
        (self.0.on_idle)();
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
        let changed = Arc::new(tokio::sync::Notify::new());
        let signal = changed.clone();
        let gate = DebugGate::new(move || signal.notify_one());
        let work = gate.try_enter().unwrap();
        let delivery = work.clone();
        assert!(gate.try_enter().is_none());
        gate.pause();
        drop(work);
        assert!(gate.active());
        drop(delivery);
        tokio::time::timeout(std::time::Duration::from_secs(1), changed.notified())
            .await
            .unwrap();
        assert!(!gate.active());
        assert!(gate.try_enter().is_none());
        gate.resume();
        let request = gate.try_enter().unwrap();
        gate.pause();
        gate.resume();
        assert!(gate.try_enter().is_none());
        drop(request);
        assert!(gate.try_enter().is_some());
    }
}
