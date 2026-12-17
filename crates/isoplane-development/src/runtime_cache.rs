use isoplane_runtime_build::{
    administration::CacheAdministration, compilation_cache::CacheInventory,
};
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use crate::error::Error;
use crate::interop::{NativeManifest, NativeText};

/// The compiled runtimes kept at `directory`, without creating it.
pub(crate) fn inventory(directory: &[u8]) -> Result<Inventory, Error> {
    Ok(CacheAdministration::at(&path(directory)?)?
        .inventory()?
        .into())
}

/// The compiled runtimes a cache holds.
pub(crate) struct Inventory {
    /// The most the cache keeps before it removes the runtimes used least recently.
    budget_bytes: u64,
    entries: Vec<CompiledRuntime>,
}

/// One compiled runtime in the cache.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompiledRuntime {
    pub bytes: u64,
    pub last_used_unix_ms: u64,
}

/// What clearing a cache did.
pub(crate) struct Cleared {
    /// The cache as clearing left it.
    remaining: Inventory,
    removed_bytes: u64,
    /// Why each remaining runtime could not be removed.
    failures: Vec<String>,
}

/// The compiled runtimes a cache holds, released with
/// `isoplane_runtime_cache_inventory_free`.
#[repr(C)]
pub struct NativeCacheInventory {
    /// The most the cache keeps before it removes the runtimes used least recently.
    pub budget_bytes: u64,
    pub entries: *mut CompiledRuntime,
    pub entries_length: usize,
}

/// What clearing a cache did, released with `isoplane_runtime_cache_cleared_free`.
#[repr(C)]
pub struct NativeCacheCleared {
    /// The cache as clearing left it.
    pub remaining: NativeCacheInventory,
    pub removed_bytes: u64,
    /// Why each remaining runtime could not be removed.
    pub failures: *mut NativeText,
    pub failures_length: usize,
}

/// Removes every compiled runtime kept at `directory`, and reports what was
/// removed, what could not be and what remains.
pub(crate) fn clear(directory: &[u8]) -> Result<Cleared, Error> {
    let report = CacheAdministration::at(&path(directory)?)?.clear()?;
    Ok(Cleared {
        removed_bytes: report.removed_bytes,
        remaining: report.remaining.into(),
        failures: report.failures.into_iter().map(|e| e.to_string()).collect(),
    })
}

/// What a shared runtime is compiled for: the settings a session of an
/// application package on it would compile it with.
#[cfg(feature = "local-debug")]
struct Preparation {
    manifest: isoplane_contracts::config::AppManifest,
    runtime_library: PathBuf,
    runtime_cache_directory: PathBuf,
    machine_roots: Option<PathBuf>,
    /// The runtime's `runtime.json`, which names its SDK and the runtime module's digest.
    runtime_identity: String,
}

/// What a shared runtime is compiled for, as the managed caller lends it for the call.
#[repr(C)]
pub struct NativeRuntimeOptions {
    pub manifest: NativeManifest,
    /// The native library, whose identity the compiled runtime depends on.
    pub runtime_library: NativeText,
    /// The absolute directory of the cache to compile into.
    pub runtime_cache_directory: NativeText,
    /// The machine's trusted roots exported as PEM, or empty to trust the shipped roots alone.
    pub machine_roots: NativeText,
    /// The runtime's `runtime.json`, which names its SDK and the runtime module's digest.
    pub runtime_identity: NativeText,
}

#[cfg(feature = "local-debug")]
impl NativeRuntimeOptions {
    /// # Safety
    /// Every text is readable for its length for this call.
    unsafe fn read(&self) -> Result<Preparation, Error> {
        // SAFETY: forwarded from the caller.
        unsafe {
            Ok(Preparation {
                manifest: self.manifest.read()?,
                runtime_library: self.runtime_library.read()?.into(),
                runtime_cache_directory: self.runtime_cache_directory.read()?.into(),
                machine_roots: self.machine_roots.optional()?.map(PathBuf::from),
                runtime_identity: self.runtime_identity.read()?.into(),
            })
        }
    }
}

/// Compiles the shared runtime `wasm` and its debug build `debug_wasm` into
/// the runtime cache, and reports whether each had to be compiled.
///
/// # Safety
/// As for `NativeRuntimeOptions::read`.
#[cfg(feature = "local-debug")]
pub(crate) unsafe fn prepare(
    wasm: &[u8],
    debug_wasm: &[u8],
    options: &NativeRuntimeOptions,
) -> Result<crate::cache_report::RuntimePreparation, Error> {
    // SAFETY: forwarded from the caller.
    let options = unsafe { options.read()? };
    prepare_runtime(wasm, debug_wasm, options).map_err(Error::RuntimePreparation)
}

#[cfg(not(feature = "local-debug"))]
pub(crate) unsafe fn prepare(
    _: &[u8],
    _: &[u8],
    _: &NativeRuntimeOptions,
) -> Result<crate::cache_report::RuntimePreparation, Error> {
    Err(Error::RuntimePreparation(anyhow::anyhow!(
        "runtime priming requires local debugger support"
    )))
}

#[cfg(feature = "local-debug")]
fn prepare_runtime(
    wasm: &[u8],
    debug_wasm: &[u8],
    options: Preparation,
) -> anyhow::Result<crate::cache_report::RuntimePreparation> {
    use isoplane_contracts::identity::RuntimeVersion;
    use isoplane_runtime_build::{baseline::RuntimePair, runtime_validation::SdkRuntime};
    use isoplane_sandbox::wasm_sandbox::{api::ModuleInput, image::application::ApplicationBundle};

    let admin = developer_cache(&options.runtime_cache_directory, &options.runtime_library)?;
    let identity = SdkRuntime::from_json(options.runtime_identity.as_bytes())?;
    use isoplane_local::trust::{GuestTrustStore, TrustInputs};
    let trust = GuestTrustStore::load(TrustInputs::Development {
        machine_roots: options.machine_roots,
    })?
    .files();
    let ordinary = ApplicationBundle::new(
        ModuleInput::new(wasm),
        profile(&options.manifest, trust),
        RuntimeVersion::SharedRuntime {
            sdk_version: identity.sdk_version.clone(),
        },
        &options.manifest,
        Default::default(),
        None,
        Default::default(),
    )
    .baseline();
    let pair = RuntimePair {
        identity,
        ordinary,
        debug: ModuleInput::new(debug_wasm),
        baselines: isoplane_local::artifacts::ProjectBaselines::default(),
    };
    // The CLI invokes this standalone command without running a project.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(admin.prepare_runtime(pair))?;
    Ok(crate::cache_report::RuntimePreparation {
        baseline_compiled: result.baseline_compiled,
        debug_compiled: result.debug_compiled,
    })
}

pub(crate) fn developer_cache(
    root: &std::path::Path,
    library: &std::path::Path,
) -> Result<
    CacheAdministration<isoplane_runtime_build::compilation_cache::ProjectCompiler>,
    isoplane_runtime_build::administration::AdminError,
> {
    // SAFETY: the managed CLI selects per-user runtime storage outside the
    // project and supplies its loaded library. Only the compiler writes there.
    unsafe { CacheAdministration::at(root)?.for_development(library) }
}

pub(crate) fn profile(
    manifest: &isoplane_contracts::config::AppManifest,
    platform_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
) -> isoplane_sandbox::wasm_sandbox::SandboxProfile {
    isoplane_sandbox::wasm_sandbox::SandboxProfile {
        // A development session needs no precommitted server pool on Windows.
        pooling: false,
        max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
            manifest.memory_max_bytes(),
        ),
        platform_files,
        ..Default::default()
    }
}

fn path(directory: &[u8]) -> Result<PathBuf, Error> {
    std::str::from_utf8(directory)
        .ok()
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute())
        .ok_or(Error::CacheDirectory)
}

impl From<CacheInventory> for Inventory {
    fn from(cache: CacheInventory) -> Self {
        Self {
            budget_bytes: cache.budget.0,
            entries: cache
                .entries
                .into_iter()
                .map(|entry| CompiledRuntime {
                    bytes: entry.bytes,
                    last_used_unix_ms: entry
                        .last_used
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |since| {
                            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                        }),
                })
                .collect(),
        }
    }
}

impl Inventory {
    /// The inventory as the managed caller receives it.
    pub(crate) fn native(self) -> NativeCacheInventory {
        let (entries, entries_length) = crate::interop::owned(self.entries);
        NativeCacheInventory {
            budget_bytes: self.budget_bytes,
            entries,
            entries_length,
        }
    }
}

impl NativeCacheInventory {
    /// # Safety
    /// `self` came from `Inventory::native` and is released once.
    pub(crate) unsafe fn release(self) {
        // SAFETY: forwarded from the caller.
        drop(unsafe { crate::interop::release(self.entries, self.entries_length) });
    }
}

impl Cleared {
    /// The report as the managed caller receives it.
    pub(crate) fn native(self) -> NativeCacheCleared {
        let (failures, failures_length) =
            crate::interop::owned(self.failures.into_iter().map(NativeText::owned).collect());
        NativeCacheCleared {
            remaining: self.remaining.native(),
            removed_bytes: self.removed_bytes,
            failures,
            failures_length,
        }
    }
}

impl NativeCacheCleared {
    /// # Safety
    /// `self` came from `Cleared::native` and is released once.
    pub(crate) unsafe fn release(self) {
        // SAFETY: forwarded from the caller.
        unsafe {
            self.remaining.release();
            for failure in crate::interop::release(self.failures, self.failures_length) {
                failure.release();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(root: &tempfile::TempDir) -> Vec<u8> {
        root.path()
            .join("runtimes")
            .to_str()
            .expect("a temporary path is UTF-8")
            .as_bytes()
            .to_vec()
    }

    #[test]
    fn an_inventory_of_a_cache_no_session_has_filled_is_empty_and_creates_nothing() {
        let root = tempfile::tempdir().expect("directory");
        let report = inventory(&directory(&root)).expect("inventory");
        assert!(
            report.entries.is_empty(),
            "a cache that does not exist holds nothing"
        );
        assert!(
            !root.path().join("runtimes").exists(),
            "inspecting a cache must not create it"
        );
    }

    #[test]
    fn clearing_reports_the_bytes_it_removed_and_leaves_the_cache_empty() {
        let root = tempfile::tempdir().expect("directory");
        use isoplane_runtime_build::compilation_cache::retention::{
            Retention, RUNTIME_CACHE_BYTES,
        };
        let storage =
            Retention::new(root.path().join("runtimes"), RUNTIME_CACHE_BYTES).expect("cache");
        let lease = storage
            .lease(isoplane_runtime_build::compilation_cache::retention::StorageKey([7; 32]))
            .expect("lease");
        std::fs::write(lease.directory().join("runtime.cwasm"), [0; 4096]).expect("artifact");
        drop(lease);
        let before = inventory(&directory(&root)).expect("inventory");
        assert_eq!(
            before
                .entries
                .iter()
                .map(|entry| entry.bytes)
                .collect::<Vec<_>>(),
            [4096],
            "an inventory must size each compiled runtime"
        );
        let cleared = clear(&directory(&root)).expect("clear");
        assert_eq!(
            (
                cleared.removed_bytes,
                cleared.remaining.entries.len(),
                cleared.failures.len()
            ),
            (4096, 0, 0),
            "clearing must remove every compiled runtime and say how much it freed"
        );
    }

    #[test]
    fn a_relative_cache_directory_is_refused() {
        assert!(
            matches!(inventory(b"relative/runtimes"), Err(Error::CacheDirectory)),
            "a cache is named by an absolute path, never one resolved against a working directory"
        );
    }
}

#[cfg(all(test, feature = "local-debug"))]
mod priming;

#[cfg(test)]
mod profiles;
