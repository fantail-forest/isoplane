//! Cache commands translate owned reports into managed buffers exactly
//! once, after the administrator has completed the requested operation.
use super::{
    boundary,
    error::Error,
    output, record, values,
    values::{NativeManifest, NativeText},
    NativeResult,
};
use crate::session::runtime;
use isoplane_runtime_build::administration::{CacheAdministration, CacheInventory, ClearReport};
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

/// One compiled runtime in the cache.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompiledRuntime {
    pub bytes: u64,
    pub last_used_unix_ms: u64,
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
    unsafe fn read(&self) -> Result<runtime::Preparation, Error> {
        // SAFETY: forwarded from the caller.
        unsafe {
            Ok(runtime::Preparation {
                manifest: self.manifest.read()?,
                runtime_library: self.runtime_library.read()?.into(),
                runtime_cache_directory: self.runtime_cache_directory.read()?.into(),
                machine_roots: self.machine_roots.optional()?.map(PathBuf::from),
                identity: isoplane_contracts::identity::SdkRuntime::from_json(
                    self.runtime_identity.read()?.as_bytes(),
                )
                .map_err(|cause| Error::RuntimePreparation(cause.into()))?,
            })
        }
    }
}

/// What preparing a shared runtime ahead of its first session did.
#[repr(C)]
pub struct RuntimePreparation {
    /// Whether the runtime baseline was compiled, rather than found in the cache.
    pub baseline_compiled: bool,
    /// Whether the debug runtime was compiled, rather than found in the cache.
    pub debug_compiled: bool,
}

fn path(directory: &[u8]) -> Result<PathBuf, Error> {
    std::str::from_utf8(directory)
        .ok()
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute())
        .ok_or(Error::CacheDirectory)
}

fn inventory_at(directory: &[u8]) -> Result<CacheInventory, Error> {
    Ok(CacheAdministration::at(&path(directory)?)?.inventory()?)
}

fn clear(directory: &[u8]) -> Result<ClearReport, Error> {
    Ok(CacheAdministration::at(&path(directory)?)?.clear()?)
}

impl From<CacheInventory> for NativeCacheInventory {
    fn from(cache: CacheInventory) -> Self {
        let (entries, entries_length) = values::owned(
            cache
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
        );
        Self {
            budget_bytes: cache.budget.0,
            entries,
            entries_length,
        }
    }
}

impl From<ClearReport> for NativeCacheCleared {
    fn from(report: ClearReport) -> Self {
        let (failures, failures_length) = values::owned(
            report
                .failures
                .into_iter()
                .map(|error| NativeText::owned(error.to_string()))
                .collect(),
        );
        Self {
            remaining: report.remaining.into(),
            removed_bytes: report.removed_bytes,
            failures,
            failures_length,
        }
    }
}

impl NativeCacheInventory {
    /// # Safety
    /// `self` was returned to the managed caller and is released once.
    unsafe fn release(self) {
        // SAFETY: forwarded from the caller.
        drop(unsafe { values::release(self.entries, self.entries_length) });
    }
}

impl NativeCacheCleared {
    /// # Safety
    /// `self` was returned to the managed caller and is released once.
    unsafe fn release(self) {
        // SAFETY: forwarded from the caller.
        unsafe {
            self.remaining.release();
            for failure in values::release(self.failures, self.failures_length) {
                failure.release();
            }
        }
    }
}

/// Compiles the shared runtime `wasm` and its debug build `debug_wasm` into
/// the runtime cache, and reports whether each had to be compiled.
///
/// # Safety
/// As for `NativeRuntimeOptions::read`.
#[cfg(feature = "local-debug")]
unsafe fn prepare(
    wasm: &[u8],
    debug_wasm: &[u8],
    options: &NativeRuntimeOptions,
) -> Result<RuntimePreparation, Error> {
    // SAFETY: forwarded from the caller.
    let options = unsafe { options.read()? };
    let result =
        runtime::prepare_runtime(wasm, debug_wasm, options).map_err(Error::RuntimePreparation)?;
    Ok(RuntimePreparation {
        baseline_compiled: result.baseline_compiled,
        debug_compiled: result.debug_compiled,
    })
}

#[cfg(not(feature = "local-debug"))]
unsafe fn prepare(
    _: &[u8],
    _: &[u8],
    _: &NativeRuntimeOptions,
) -> Result<RuntimePreparation, Error> {
    Err(Error::RuntimePreparation(
        runtime::PrimingError::Unavailable,
    ))
}

/// Reports the compiled runtimes in the per-user runtime cache at the
/// absolute UTF-8 `directory`: the cache's byte budget and each runtime's
/// size and last use. A directory that does not exist is an empty cache and
/// is not created. Release the report with `isoplane_runtime_cache_inventory_free`.
///
/// # Safety
/// The nonempty buffer points to readable memory for its length and remains
/// alive and unchanged for the call, and `inventory` is writable for the call.
/// The managed wrapper pins both.
#[no_mangle]
pub unsafe extern "C" fn isoplane_runtime_cache_inventory(
    directory: *const u8,
    directory_length: usize,
    inventory: *mut NativeCacheInventory,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed wrapper pins the supplied path and the report's storage.
        let (directory, inventory) = unsafe {
            (
                values::lent(directory, directory_length)?,
                output(inventory)?,
            )
        };
        inventory.write(inventory_at(directory)?.into());
        Ok(())
    })
}

/// Releases a report of `isoplane_runtime_cache_inventory`.
///
/// # Safety
/// Pass an unchanged report exactly once, after all its readers finish.
#[no_mangle]
pub unsafe extern "C" fn isoplane_runtime_cache_inventory_free(inventory: NativeCacheInventory) {
    // SAFETY: the caller returns the unchanged report this library allocated.
    unsafe { inventory.release() };
}

/// Removes every compiled runtime from the per-user runtime cache at the
/// absolute UTF-8 `directory`, including one a running session uses, and
/// reports the bytes removed, the runtimes that remain and why each could
/// not be removed. Release the report with `isoplane_runtime_cache_cleared_free`.
///
/// # Safety
/// As for `isoplane_runtime_cache_inventory`.
#[no_mangle]
pub unsafe extern "C" fn isoplane_runtime_cache_clear(
    directory: *const u8,
    directory_length: usize,
    cleared: *mut NativeCacheCleared,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed wrapper pins the supplied path and the report's storage.
        let (directory, cleared) =
            unsafe { (values::lent(directory, directory_length)?, output(cleared)?) };
        cleared.write(clear(directory)?.into());
        Ok(())
    })
}

/// Releases a report of `isoplane_runtime_cache_clear`.
///
/// # Safety
/// Pass an unchanged report exactly once, after all its readers finish.
#[no_mangle]
pub unsafe extern "C" fn isoplane_runtime_cache_cleared_free(cleared: NativeCacheCleared) {
    // SAFETY: the caller returns the unchanged report this library allocated.
    unsafe { cleared.release() };
}

/// Compiles a shared runtime and its debug build into the runtime cache ahead
/// of the first session on them, as that session would, and reports whether
/// each had to be compiled.
///
/// # Safety
/// Both modules and the options stay pinned and readable, and `prepared`
/// writable, for this call.
#[no_mangle]
pub unsafe extern "C" fn isoplane_runtime_prepare(
    wasm: *const u8,
    wasm_length: usize,
    debug_wasm: *const u8,
    debug_wasm_length: usize,
    options: *const NativeRuntimeOptions,
    prepared: *mut RuntimePreparation,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed wrapper pins the modules, the options and the report's storage.
        unsafe {
            let wasm = values::lent(wasm, wasm_length)?;
            let debug_wasm = values::lent(debug_wasm, debug_wasm_length)?;
            let report = prepare(wasm, debug_wasm, record(options)?)?;
            output(prepared)?.write(report);
        }
        Ok(())
    })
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
        let report = inventory_at(&directory(&root)).expect("inventory");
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
        use isoplane_runtime_build::testing::{Retention, RUNTIME_CACHE_BYTES};
        let storage =
            Retention::new(root.path().join("runtimes"), RUNTIME_CACHE_BYTES).expect("cache");
        let lease = storage
            .lease(isoplane_runtime_build::testing::StorageKey([7; 32]))
            .expect("lease");
        std::fs::write(lease.directory().join("runtime.cwasm"), [0; 4096]).expect("artifact");
        drop(lease);
        let before = inventory_at(&directory(&root)).expect("inventory");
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
            matches!(
                inventory_at(b"relative/runtimes"),
                Err(Error::CacheDirectory)
            ),
            "a cache is named by an absolute path, never one resolved against a working directory"
        );
    }
}
