//! SDK cache priming can produce no application layer or release.
use super::*;
use isoplane_contracts::identity::SdkRuntime;
use isoplane_sandbox::wasm_sandbox::ModuleInput;

pub(crate) struct DebugCompilation {
    pub module: isoplane_sandbox::wasm_sandbox::DebugModule,
    pub compilation: crate::compilation_cache::Compilation,
}

/// Inputs for priming the two compiler profiles shipped with one SDK.
pub struct RuntimePair<P> {
    /// SDK metadata checked against the ordinary runtime before priming.
    pub identity: SdkRuntime,
    /// Runtime module, preparation settings and files for ordinary execution.
    pub ordinary: BaselineRequest,
    /// Portable debugger module. Priming compiles it without starting a session.
    pub debug: ModuleInput,
    /// Provider responsible for acquiring the ordinary runtime image.
    pub baselines: P,
}

/// Independent cache outcomes for a completed priming request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimePreparation {
    /// True if the ordinary runtime needed compilation.
    pub baseline_compiled: bool,
    /// True if the debugger module needed compilation.
    pub debug_compiled: bool,
}

impl BaselinePreparation<HostLibrary> {
    pub(crate) async fn prime(
        &self,
        pair: RuntimePair<impl RuntimeBaselines>,
    ) -> Result<RuntimePreparation, BaselineBuildError> {
        let mut profile = pair.ordinary.source.policy.clone();
        let baseline = pair
            .baselines
            .acquire(Self::entry(&self.cache, pair.ordinary)?)
            .await?;
        // Nothing in debug validation or compilation invalidates the
        // completed ordinary entry. In particular never initialize debug code.
        profile.purpose = ModulePurpose::Debug;
        let profile = BuildProfile {
            engine: baseline.image.engine().clone(),
            module: profile,
        };
        let builder = self.clone();
        let debug = tokio::task::spawn_blocking(move || builder.debug(profile, pair.debug))
            .await
            .map_err(|e| BaselineBuildError::Compile(CacheError::Compile(e.into())))??;
        Ok(RuntimePreparation {
            baseline_compiled: baseline.compiled,
            debug_compiled: debug.compilation.compiled(),
        })
    }

    /// Debug attachment and cache priming validate the original bytes and
    /// use the same separate profile. This cannot produce a runtime image.
    pub(crate) fn debug(
        &self,
        profile: BuildProfile,
        module: ModuleInput,
    ) -> Result<DebugCompilation, BaselineBuildError> {
        if profile.module.purpose != ModulePurpose::Debug {
            return Err(ValidationError::UnauthorizedProfile.into());
        }
        let validated =
            RuntimeValidation::for_profile(&profile).validate(RuntimeInput(module), &profile)?;
        let lease = self.cache.compiled_debug(&validated)?;
        let module = profile
            .engine
            .debug_module(validated.admitted(), lease.code)
            .map_err(|_| ValidationError::UnauthorizedProfile)?;
        Ok(DebugCompilation {
            module,
            compilation: lease.compilation,
        })
    }
}
