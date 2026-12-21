//! One trusted directory per compilation domain. Content keys include
//! both the portable module identity and the sandbox compatibility profile.
//! Retention manages independent leases on sets of compiled artifacts.
use anyhow::{bail, Context, Result};
use isoplane_contracts::capacity::InitializationSlot;
use isoplane_sandbox::wasm_sandbox::{
    CompiledModule, CompilerInput, ModuleHash, ModulePurpose, NativeInputError, RuntimeCode,
};

#[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
use isoplane_sandbox::wasm_sandbox::WasmSandbox;

pub(crate) mod retention;
mod storage;
use storage::write_atomic;
#[cfg(feature = "test-util")]
pub use storage::ArtifactPaths;
#[cfg(not(feature = "test-util"))]
pub(crate) use storage::ArtifactPaths;

/// How the compiler obtained the native module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compilation {
    /// The cache held no artifact for the module, so one was compiled.
    Compiled,
    /// The artifact an earlier load compiled was mapped.
    Reused,
}

impl Compilation {
    /// Whether the compiler ran.
    pub fn compiled(self) -> bool {
        self == Self::Compiled
    }
}

/// A checked native module and the cost of obtaining it.
#[derive(Clone)]
pub struct CompilationOutput {
    /// Bound to this compiler and the backing files held by its storage lease.
    pub code: CompiledModule,
    /// Whether loading it compiled the module or mapped an earlier compilation.
    pub compilation: Compilation,
}

/// Failures at the compiler cache boundary. Invalid hits are never
/// silently rebuilt. The administrator can evict an unusable entry.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// A present entry failed verification or conflicts with another writer.
    #[error("corrupt compiled artifact: {0:#}")]
    Corrupt(#[source] anyhow::Error),
    /// The requested input or engine profile differs from the compiled entry.
    #[error("compiled cache entry does not match the requested portable input or engine profile")]
    Incompatible,
    /// A miss could not be compiled into a usable native artifact.
    #[error("compiling a runtime: {0:#}")]
    Compile(#[source] anyhow::Error),
    /// A storage operation failed. The same key can be retried.
    #[error("compiler storage: {0:#}")]
    Io(#[source] anyhow::Error),
}

impl From<NativeInputError> for CacheError {
    fn from(error: NativeInputError) -> Self {
        match error {
            NativeInputError::Corrupt(cause) => Self::Corrupt(cause),
            NativeInputError::Incompatible(_) => Self::Incompatible,
            NativeInputError::Io(cause) => Self::Io(cause),
        }
    }
}

/// Pins a verified native mapping and its exact admitted identity until
/// the baseline has been built. The code remains private to the sandbox.
#[derive(Clone)]
pub(crate) struct CodeLease {
    code: RuntimeCode,
    compilation: Compilation,
}

impl CodeLease {
    /// Report whether this lease required a new native compilation.
    pub(crate) fn compilation(&self) -> Compilation {
        self.compilation
    }
    pub(crate) fn into_code(self) -> RuntimeCode {
        self.code
    }
}

/// Storage for one compilation domain. The scope fixes the operations
/// available on this handle. Inventory access alone cannot map native code.
#[derive(Clone)]
pub(crate) struct CompilationCache<Scope = NativeStorage> {
    scope: Scope,
}

/// An authorized native directory. A mapping can outlive the cache handle.
/// Builders using this directory handle share one initialization slot.
#[derive(Clone)]
pub struct NativeStorage {
    directory: std::path::PathBuf,
    backing: Option<std::sync::Arc<retention::StorageLease>>,
    initialization: InitializationSlot,
}

/// A development cache bound to one build of the native host library.
/// It grants entry leases for that build and has no clear operation.
#[derive(Clone)]
pub struct HostLibrary {
    directory: std::path::PathBuf,
    fingerprint: std::sync::Arc<blake3::Hasher>,
}

/// Runtime storage observed at the time of an inventory or clear.
pub struct CacheInventory {
    /// Target byte limit for retained entries.
    pub budget: retention::CacheBytes,
    /// Size and last-use information for each compiled runtime.
    pub entries: Vec<retention::Entry>,
}

/// Cache contents and removal outcomes after a clear attempt.
pub struct ClearReport {
    /// Inventory after processing the removal requests.
    pub remaining: CacheInventory,
    /// Bytes attributed to removed entries.
    pub removed_bytes: u64,
    /// Entry-specific removal errors.
    pub failures: Vec<retention::RemovalFailure>,
}

impl CompilationCache<std::path::PathBuf> {
    pub(crate) fn for_administration(directory: std::path::PathBuf) -> Self {
        Self { scope: directory }
    }

    fn open(&self) -> Result<Option<retention::Retention>, CacheError> {
        let directory = &self.scope;
        if !cache_path_exists(directory, true)? {
            return Ok(None);
        }
        let marker = directory.join(".storage.lock");
        match std::fs::symlink_metadata(&marker) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(CacheError::Corrupt(
                    retention::Error::Unowned(directory.clone()).into(),
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::read_dir(directory)
                    .map_err(|e| CacheError::Io(e.into()))?
                    .next()
                    .is_none()
                {
                    return Ok(None);
                }
                return Err(CacheError::Corrupt(
                    retention::Error::Unowned(directory.clone()).into(),
                ));
            }
            Err(error) => return Err(CacheError::Io(error.into())),
        }
        retention::Retention::new(directory.clone(), retention::RUNTIME_CACHE_BYTES)
            .map(Some)
            .map_err(|e| CacheError::Io(e.into()))
    }

    /// # Safety
    /// The root and its native entries must be owned by the developer.
    /// No project or downloaded application may supply its contents.
    pub(crate) unsafe fn bind_library(
        self,
        library: &std::path::Path,
    ) -> Result<CompilationCache<HostLibrary>, CacheError> {
        // Never adopt another directory or create state just to inspect it.
        self.open()?;
        let mut native = blake3::Hasher::new();
        let file = std::fs::File::open(library).map_err(|e| CacheError::Io(e.into()))?;
        native
            .update_reader(file)
            .map_err(|e| CacheError::Io(e.into()))?;
        Ok(CompilationCache {
            scope: HostLibrary {
                directory: self.scope,
                fingerprint: std::sync::Arc::new(native),
            },
        })
    }

    pub(crate) fn inventory(&self) -> Result<CacheInventory, CacheError> {
        let entries = match self.open()? {
            Some(storage) => storage.entries().map_err(|e| CacheError::Io(e.into()))?,
            None => Vec::new(),
        };
        Ok(CacheInventory {
            budget: retention::RUNTIME_CACHE_BYTES,
            entries,
        })
    }

    pub(crate) fn clear(&self) -> Result<ClearReport, CacheError> {
        match self.open()? {
            Some(storage) => storage.clear().map_err(|e| CacheError::Io(e.into())),
            None => Ok(ClearReport {
                remaining: CacheInventory {
                    budget: retention::RUNTIME_CACHE_BYTES,
                    entries: vec![],
                },
                removed_bytes: 0,
                failures: vec![],
            }),
        }
    }
}

impl CompilationCache<HostLibrary> {
    /// The host library and the artifact digest together select the entry.
    /// Its mapped code remains pinned even after a clear.
    pub(crate) fn lease(
        &self,
        artifact: &[u8; 32],
    ) -> Result<std::sync::Arc<retention::StorageLease>, CacheError> {
        let mut key = (*self.scope.fingerprint).clone();
        key.update(artifact);
        let storage =
            retention::Retention::new(self.scope.directory.clone(), retention::RUNTIME_CACHE_BYTES)
                .map_err(|e| CacheError::Io(e.into()))?;
        let lease = storage
            .lease(retention::StorageKey(*key.finalize().as_bytes()))
            .map_err(|e| CacheError::Io(e.into()))?;
        Ok(std::sync::Arc::new(lease))
    }

    #[cfg(feature = "local-debug")]
    pub(crate) fn compiled_debug(
        &self,
        runtime: &crate::runtime_validation::ValidatedRuntime,
    ) -> Result<CompilationOutput, CacheError> {
        if runtime.profile().module.purpose != ModulePurpose::Debug {
            return Err(CacheError::Incompatible);
        }
        let lease = self.lease(&runtime.admitted().source().digest().0)?;
        // SAFETY: the authorization for this compiler covers all entries
        // under its root. The code lease retains the verified entry.
        let compiler = unsafe { NativeStorage::from_lease(lease) }?;
        let input = runtime
            .profile()
            .engine
            .compilation(runtime.admitted(), ModulePurpose::Debug)
            .ok_or(CacheError::Incompatible)?;
        CompilationCache::native(&compiler).lookup(input)
    }
}

impl NativeStorage {
    #[cfg(any(test, feature = "test-util"))]
    pub fn key(engine: &WasmSandbox, template_wasm: &[u8]) -> String {
        CompilationCache::artifact_key(ModuleHash::of(template_wasm), engine.compiler_fingerprint())
    }

    #[cfg(feature = "test-util")]
    /// Precompile a portable input under its content key. Neither file
    /// replaces an existing winner, even with concurrent writers.
    pub fn write(
        engine: &WasmSandbox,
        template_wasm: &[u8],
        dir: &std::path::Path,
    ) -> Result<ArtifactPaths> {
        let paths = ArtifactPaths::new(dir, &Self::key(engine, template_wasm));
        let artifact = engine.precompile(template_wasm)?;
        Self::create_directory(dir)?;
        check_directory(dir)?;
        write_atomic(&paths.meta, &artifact.meta)?;
        write_atomic(&paths.cwasm, &artifact.cwasm)?;
        Ok(paths)
    }

    /// The private directory holding this cache's native artifacts.
    pub fn directory(&self) -> &std::path::Path {
        &self.directory
    }

    /// Create missing cache directories with private permissions on Unix.
    /// Existing directories are unchanged; this does not establish native-code provenance.
    pub fn create_directory(directory: &std::path::Path) -> Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(directory).with_context(|| {
            format!("creating private compilation cache {}", directory.display())
        })?;
        Ok(())
    }

    /// Opens `directory` as a compilation cache, creating it when absent.
    /// Refuses symlinks, non-directory roots and, on Unix, group/other write permissions.
    /// These checks do not establish compiler provenance; the caller still supplies it.
    ///
    /// # Safety
    /// The directory must contain only artifacts written by the local
    /// compiler for their content-addressed keys. All writers
    /// must retain that rule, keep the resolved directory path under trusted ownership,
    /// and replace files atomically; replacing bytes in place
    /// while an entry is mapped can cause process faults or native-code substitution.
    pub unsafe fn from_trusted_directory(
        directory: std::path::PathBuf,
    ) -> Result<Self, CacheError> {
        Self::create_directory(&directory).map_err(CacheError::Io)?;
        check_directory(&directory)?;
        Ok(Self {
            directory: directory
                .canonicalize()
                .context("resolving compiler-owned cache")
                .map_err(CacheError::Io)?,
            backing: None,
            initialization: InitializationSlot::default(),
        })
    }

    #[cfg(any(feature = "local-debug", feature = "test-util"))]
    /// Open a leased compiler directory. Its mapping stays pinned even
    /// after the cache handle itself is dropped.
    ///
    /// # Safety
    /// All writers must obey the trusted directory contract of
    /// [NativeStorage::from_trusted_directory].
    pub unsafe fn from_lease(
        lease: std::sync::Arc<retention::StorageLease>,
    ) -> Result<Self, CacheError> {
        // SAFETY: the caller established provenance for this lease.
        let mut compiler = unsafe { Self::from_trusted_directory(lease.directory().into()) }?;
        compiler.backing = Some(lease);
        Ok(compiler)
    }

    pub(crate) fn initialization_slot(&self) -> &InitializationSlot {
        &self.initialization
    }

    #[cfg(feature = "rust-guests")]
    /// A self-contained application can only supply the output of module admission.
    pub fn application(
        &self,
        engine: &WasmSandbox,
        admitted: &isoplane_sandbox::wasm_sandbox::AdmittedModule,
    ) -> Result<CompilationOutput, CacheError> {
        let input = engine
            .compilation(admitted, ModulePurpose::Application)
            .ok_or(CacheError::Incompatible)?;
        CompilationCache::native(self).lookup(input)
    }

    /// Raw portable inputs are confined to the host's fixture builders.
    #[cfg(any(test, feature = "test-util"))]
    pub fn load(&self, engine: &WasmSandbox, wasm: &[u8]) -> Result<CompilationOutput> {
        Ok(CompilationCache::native(self).lookup(engine.fixture_compilation(wasm)?)?)
    }
}

impl CompilationCache<NativeStorage> {
    /// The artifact-cache key, including the module, engine, ABI and storage format.
    /// Computing it does not compile the module.
    fn artifact_key(module: ModuleHash, fingerprint: &str) -> String {
        format!(
            "{}-{}-abi{}-format{}",
            module.hex(),
            fingerprint,
            isoplane_contracts::guest::ABI_REV,
            isoplane_sandbox::wasm_sandbox::ARTIFACT_FORMAT
        )
    }

    pub(crate) fn native(storage: &NativeStorage) -> Self {
        Self {
            scope: storage.clone(),
        }
    }

    pub(crate) fn storage(&self) -> &NativeStorage {
        &self.scope
    }

    /// Pin only the code matching this exact baseline admission and profile.
    pub(crate) fn get_or_compile(
        &self,
        runtime: &crate::runtime_validation::ValidatedRuntime,
    ) -> Result<CodeLease, CacheError> {
        if runtime.profile().module.purpose != ModulePurpose::Baseline {
            return Err(CacheError::Incompatible);
        }
        let engine = &runtime.profile().engine;
        let input = engine
            .compilation(runtime.admitted(), ModulePurpose::Baseline)
            .ok_or(CacheError::Incompatible)?;
        let image = self.lookup(input)?;
        let code = engine
            .runtime_code(runtime.admitted(), image.code)
            .ok_or(CacheError::Incompatible)?;
        Ok(CodeLease {
            code,
            compilation: image.compilation,
        })
    }

    fn lookup(&self, input: CompilerInput<'_>) -> Result<CompilationOutput, CacheError> {
        let paths = ArtifactPaths::new(
            &self.scope.directory,
            &Self::artifact_key(input.digest(), input.fingerprint()),
        );
        let (sidecar, code) = retry_io(|| {
            check_directory(&self.scope.directory)?;
            Ok((
                cache_path_exists(&paths.meta, false)?,
                cache_path_exists(&paths.cwasm, false)?,
            ))
        })?;
        let read = || {
            let bytes =
                retry_io(|| std::fs::read(&paths.meta).map_err(|e| CacheError::Io(e.into())))?;
            input.check_native_input(&bytes).map_err(CacheError::from)
        };
        // A present sidecar must match before compilation, even if the
        // native file is missing. Keep its check through the final mapping.
        let checked = sidecar.then(read).transpose()?;
        let compilation = if sidecar && code {
            Compilation::Reused
        } else {
            let artifact = input
                .precompile()
                .map_err(|error| CacheError::Compile(error.into()))?;
            retry_io(|| write_atomic(&paths.meta, &artifact.meta))?;
            retry_io(|| write_atomic(&paths.cwasm, &artifact.cwasm))?;
            Compilation::Compiled
        };
        let artifact = match checked {
            Some(artifact) => artifact,
            None => read()?,
        };
        // SAFETY: construction established the provenance of the directory.
        // Only the trusted compiler publishes files there, atomically and
        // without replacing inodes retained by active mappings.
        let mut code =
            retry_io(|| unsafe { artifact.deserialize_file(&paths.cwasm) }.map_err(Into::into))?;
        if let Some(lease) = &self.scope.backing {
            code.retain_storage(lease.clone());
        }
        Ok(CompilationOutput { code, compilation })
    }
}

/// Retry only the interrupted storage operation on the same key and
/// bytes. A failed write or map must not repeat compilation or lose its cost.
fn retry_io<T>(operation: impl Fn() -> Result<T, CacheError>) -> Result<T, CacheError> {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    let result = operation();
    if let Err(CacheError::Io(error)) = &result {
        if error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|cause| matches!(cause.kind(), Interrupted | TimedOut | WouldBlock))
        {
            std::thread::yield_now();
            return operation();
        }
    }
    result
}

fn check_directory(path: &std::path::Path) -> Result<(), CacheError> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("examining compiler-owned cache {}", path.display()))
        .map_err(CacheError::Io)?;
    check_cache_path(path, metadata, true).map_err(CacheError::Io)
}

fn cache_path_exists(path: &std::path::Path, directory: bool) -> Result<bool, CacheError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            check_cache_path(path, metadata, directory).map_err(CacheError::Corrupt)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(CacheError::Io(error.into())),
    }
}

fn check_cache_path(
    path: &std::path::Path,
    metadata: std::fs::Metadata,
    directory: bool,
) -> Result<()> {
    if metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        bail!(
            "compiler-owned cache path {} is not a regular {}",
            path.display(),
            if directory { "directory" } else { "file" }
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o022 != 0 {
            bail!(
                "compiler-owned cache path {} permits group or other writers",
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unversioned_cache_entry_cannot_block_compilation_for_the_current_abi() {
        let directory = tempfile::tempdir().expect("private compiler cache");
        let cache_directory = directory.path().join("cache");
        NativeStorage::create_directory(&cache_directory).expect("private cache directory");
        let engine = WasmSandbox::new(isoplane_sandbox::wasm_sandbox::SandboxProfile {
            pooling: false,
            ..Default::default()
        })
        .expect("test engine");
        let wasm = wat::parse_str("(module (memory (export \"memory\") 1))")
            .expect("portable test module");
        let native = engine.precompile(&wasm).unwrap().cwasm;
        let previous = b"obsolete metadata from an unversioned build";
        let unversioned_key = format!(
            "{}-{}",
            ModuleHash::of(&wasm).hex(),
            engine.compiler_fingerprint()
        );
        let old = ArtifactPaths::new(&cache_directory, &unversioned_key);
        write_atomic(&old.meta, previous).expect("old ABI metadata");
        write_atomic(&old.cwasm, &native).expect("local native bytes");
        // SAFETY: the fixture's native bytes come only from the local compiler;
        // only its compatibility metadata is deliberately marked obsolete.
        let cache =
            unsafe { NativeStorage::from_trusted_directory(cache_directory) }.expect("owned cache");
        assert_eq!(
            cache
                .load(&engine, &wasm)
                .expect("compile for the current ABI")
                .compilation,
            Compilation::Compiled,
            "the obsolete entry must not be selected"
        );
        assert_eq!(
            cache
                .load(&engine, &wasm)
                .expect("reuse the current entry")
                .compilation,
            Compilation::Reused,
            "the replacement compilation must remain reusable"
        );
        assert_eq!(std::fs::read(old.meta).unwrap(), previous);
    }
}
