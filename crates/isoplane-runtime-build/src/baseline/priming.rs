//! SDK cache priming can produce no application layer or release.
use super::*;
use crate::runtime_validation::SdkRuntime;
use isoplane_sandbox::wasm_sandbox::ModuleInput;

pub(crate) struct DebugCompilation {
    pub module: isoplane_sandbox::wasm_sandbox::DebugModule,
    pub compilation: crate::compilation_cache::Compilation,
}

pub struct RuntimePair<P> {
    pub identity: SdkRuntime,
    pub ordinary: BaselineRequest,
    pub debug: ModuleInput,
    pub baselines: P,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimePreparation {
    pub baseline_compiled: bool,
    pub debug_compiled: bool,
}

impl BaselinePreparation<ProjectCompiler> {
    /// Only a compiler issued for this development host can prepare debug code.
    pub(crate) fn for_development(compiler: &ProjectCompiler) -> Self {
        Self {
            compiler: compiler.clone(),
        }
    }

    pub(crate) async fn prime(
        &self,
        pair: RuntimePair<impl RuntimeBaselines>,
    ) -> Result<RuntimePreparation, BaselineBuildError> {
        let mut profile = pair.ordinary.source.policy.clone();
        if profile.purpose != ModulePurpose::Baseline {
            return Err(ValidationError::UnauthorizedProfile.into());
        }
        let baseline = pair
            .baselines
            .acquire(&self.compiler, pair.ordinary)
            .await?;
        // Nothing in debug validation or compilation invalidates the
        // completed ordinary entry. In particular never initialize debug code.
        profile.purpose = ModulePurpose::Debug;
        let profile = BuildProfile {
            engine: baseline.image.engine().clone(),
            module: profile,
        };
        let compiler = self.clone();
        let debug = tokio::task::spawn_blocking(move || compiler.debug(profile, pair.debug))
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
        let lease = self.compiler.compiled_debug(&validated)?;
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
