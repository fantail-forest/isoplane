use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context};
use wasmtime::Store;

use isoplane_contracts::guest::imports::exports as guest_exports;

use crate::wasm_sandbox::api::{GuestImport, PlatformServices};
use crate::wasm_sandbox::image::state;
use crate::wasm_sandbox::image::{ImageBacking, ModuleHash, TemplateImage};
use crate::wasm_sandbox::store::context::StoreState;
use crate::wasm_sandbox::{Result, WasmSandbox};

/// A template's compiled artifact, as [`WasmSandbox::precompile`] produces it.
pub struct PrecompiledTemplate {
    /// The encoded metadata sidecar that identifies and vouches for `cwasm`.
    pub meta: Vec<u8>,
    /// The serialized native module, bare so that it can be mapped from byte 0.
    pub cwasm: Vec<u8>,
}

/// How a compilation cache supplied a template.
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

/// A template loaded through a compilation cache.
pub struct LoadedTemplate {
    /// The loaded template.
    pub template: TemplateImage,
    /// Whether loading it compiled the module or mapped an earlier compilation.
    pub compilation: Compilation,
}

impl WasmSandbox {
    /// Compiles portable WASM locally after checking its structural declarations.
    /// Compilation runs in the host process; this does not provide process isolation.
    pub fn load_template(&self, template_wasm: &[u8]) -> Result<TemplateImage> {
        crate::wasm_sandbox::image::structural_check(template_wasm)?;
        let module = crate::wasm_sandbox::admission::compiler::compile(
            &self.inner.wasmtime,
            template_wasm,
            self.inner.cfg.compiler_stack_bytes,
        )
        .map_err(anyhow::Error::from)
        .context("compiling template module")?;
        let mut_names = crate::wasm_sandbox::image::exported_mutable_globals(template_wasm)?;
        let table_names = crate::wasm_sandbox::image::exported_tables(template_wasm)?;
        self.finish_template(
            module,
            ModuleHash::of(template_wasm),
            mut_names,
            table_names,
        )
    }

    /// Compile a template's wasm to the two artifact parts, the metadata
    /// sidecar and the bare `.cwasm`, under this engine's configuration.
    /// Compiling with a differently configured engine produces a `.cwasm` the
    /// load path refuses. Two files because `Module::deserialize_file` maps a
    /// path and needs the `.cwasm` to start at byte 0.
    pub fn precompile(&self, template_wasm: &[u8]) -> Result<PrecompiledTemplate> {
        let t = self.load_template(template_wasm)?;
        let cwasm = t
            .inner
            .module()
            .serialize()
            .map_err(anyhow::Error::from)
            .context("serializing compiled template")?;
        let meta = crate::wasm_sandbox::image::ArtifactMeta {
            magic: crate::wasm_sandbox::image::ARTIFACT_MAGIC,
            format: crate::wasm_sandbox::image::ARTIFACT_FORMAT,
            abi_rev: t.abi_rev,
            module_hash: t.hash.0,
            engine_fingerprint: self.inner.fingerprint.clone(),
            cwasm_hash: *blake3::hash(&cwasm).as_bytes(),
            mut_global_names: t
                .inner
                .mut_globals
                .iter()
                .map(|global| global.name.clone())
                .collect(),
            table_names: t
                .inner
                .tables
                .iter()
                .map(|table| table.name.clone())
                .collect(),
        };
        let meta = postcard::to_allocvec(&meta).context("encoding artifact metadata")?;
        Ok(PrecompiledTemplate { meta, cwasm })
    }

    /// Load a template by mapping its compiled artifact, so the code and the
    /// memory image are page cache rather than a private copy per process.
    ///
    /// The `.cwasm` is checked against the hash in `meta` before anything is
    /// mapped, so a tampered or truncated file is refused with an error. What
    /// the check cannot cover is `meta` itself, hence the unsafety.
    ///
    /// # Safety
    /// `meta` must come from a source the caller trusts to have been written
    /// by [`WasmSandbox::precompile`]: a crafted metadata plus a matching
    /// `.cwasm` bypasses wasm validation and runs as native code. The file is
    /// mapped, not read, so nothing may rewrite it while the template is
    /// alive; a truncation under the mapping is a fault inside guest code, not
    /// an error return.
    pub unsafe fn deserialize_file(
        &self,
        meta: &[u8],
        cwasm_path: &std::path::Path,
    ) -> Result<TemplateImage> {
        let meta: crate::wasm_sandbox::image::ArtifactMeta =
            postcard::from_bytes(meta).context("decoding artifact metadata")?;
        self.check_artifact_meta(&meta)?;
        let cwasm = std::fs::read(cwasm_path)
            .with_context(|| format!("reading {}", cwasm_path.display()))?;
        if *blake3::hash(&cwasm).as_bytes() != meta.cwasm_hash {
            bail!(
                "{} does not match the hash in its metadata; the artifact was tampered with or \
                 truncated and will not be mapped",
                cwasm_path.display()
            );
        }
        drop(cwasm);
        // SAFETY: the file's contents were hashed against the metadata just
        // above, and the caller vouches for the metadata (see the doc comment).
        let module =
            unsafe { wasmtime::Module::deserialize_file(&self.inner.wasmtime, cwasm_path) }
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!("mapping precompiled template {}", cwasm_path.display())
                })?;
        self.finish_template(
            module,
            ModuleHash(meta.module_hash),
            meta.mut_global_names,
            meta.table_names,
        )
    }

    fn check_artifact_meta(&self, meta: &crate::wasm_sandbox::image::ArtifactMeta) -> Result<()> {
        if meta.magic != crate::wasm_sandbox::image::ARTIFACT_MAGIC {
            bail!("not an Isoplane template artifact");
        }
        if meta.format != crate::wasm_sandbox::image::ARTIFACT_FORMAT {
            bail!(
                "template artifact format {} is not {}",
                meta.format,
                crate::wasm_sandbox::image::ARTIFACT_FORMAT
            );
        }
        if meta.engine_fingerprint != self.inner.fingerprint {
            bail!(
                "template artifact was built by engine {} but this cell is {}; artifacts are \
                 keyed by module hash and engine fingerprint",
                meta.engine_fingerprint,
                self.inner.fingerprint
            );
        }
        if meta.abi_rev != isoplane_contracts::guest::ABI_REV {
            bail!(
                "template artifact is ABI rev {} but this engine is rev {}",
                meta.abi_rev,
                isoplane_contracts::guest::ABI_REV
            );
        }
        Ok(())
    }

    /// The artifact-cache key, including the module, engine, ABI and storage format.
    /// Computing it does not compile the module.
    pub fn artifact_key(&self, template_wasm: &[u8]) -> String {
        format!(
            "{}-{}-abi{}-format{}",
            ModuleHash::of(template_wasm).hex(),
            self.inner.fingerprint,
            isoplane_contracts::guest::ABI_REV,
            crate::wasm_sandbox::image::ARTIFACT_FORMAT
        )
    }

    /// Compile a template's wasm to the two artifact files and drop the
    /// compiled module. Cranelift does not return its working set, so the
    /// intended caller is a short-lived process, after which a cell maps the
    /// result and never runs the compiler.
    pub fn precompile_to_files(
        &self,
        template_wasm: &[u8],
        dir: &std::path::Path,
    ) -> Result<ArtifactPaths> {
        let paths = ArtifactPaths::new(dir, &self.artifact_key(template_wasm));
        let artifact = self.precompile(template_wasm)?;
        CompilationCache::create_directory(dir)?;
        write_atomic(&paths.meta, &artifact.meta)?;
        write_atomic(&paths.cwasm, &artifact.cwasm)?;
        Ok(paths)
    }

    /// Load a template by mapping its artifact, compiling one first only when
    /// the cache does not have it.
    ///
    /// # Safety
    /// `dir` must be written only by this process through
    /// [`WasmSandbox::precompile_to_files`]. A cache another writer can reach
    /// can hand this cell arbitrary code; see [`WasmSandbox::deserialize_file`].
    pub unsafe fn load_mapped(
        &self,
        template_wasm: &[u8],
        dir: &std::path::Path,
    ) -> Result<LoadedTemplate> {
        let paths = ArtifactPaths::new(dir, &self.artifact_key(template_wasm));
        let compilation = if paths.meta.exists() && paths.cwasm.exists() {
            Compilation::Reused
        } else {
            self.precompile_to_files(template_wasm, dir)?;
            Compilation::Compiled
        };
        let meta = std::fs::read(&paths.meta)
            .with_context(|| format!("reading {}", paths.meta.display()))?;
        let identity: crate::wasm_sandbox::image::ArtifactMeta =
            postcard::from_bytes(&meta).context("decoding cached input identity")?;
        if identity.module_hash != ModuleHash::of(template_wasm).0 {
            bail!("compiled cache entry does not match the requested portable input");
        }
        // SAFETY: the caller vouches for `dir`, which is where `meta` came from.
        let template = unsafe { self.deserialize_file(&meta, &paths.cwasm) }?;
        Ok(LoadedTemplate {
            template,
            compilation,
        })
    }

    pub(crate) fn finish_template(
        &self,
        module: wasmtime::Module,
        hash: ModuleHash,
        mut_names: Vec<String>,
        table_names: Vec<String>,
    ) -> Result<TemplateImage> {
        // Instantiate once to read back the pre-initialised image: the
        // baseline the page diff runs against. Activation maps wasmtime's own
        // CoW image and never copies from this.
        let called_import = Arc::new(AtomicBool::new(false));
        let mut probe_state = StoreState::new(
            Box::new(DenyAll {
                called: called_import.clone(),
            }),
            &self.inner.cfg,
        );
        probe_state.clock_ms = 0;
        let mut store = Store::new(&self.inner.wasmtime, probe_state);
        store.limiter(|d| &mut d.limits);
        store.set_epoch_deadline(u64::MAX / 2);

        let inst = self
            .inner
            .linker
            .instantiate(&mut store, &module)
            .map_err(anyhow::Error::from)
            .context("instantiating the template to read its pre-initialized image")?;
        if called_import.load(Ordering::Relaxed) {
            bail!(
                "template instantiation called a host import; a template whose start function \
                 reaches the host would bake one host response into every instance"
            );
        }

        let memory = inst
            .get_memory(&mut store, guest_exports::MEMORY)
            .with_context(|| format!("template does not export `{}`", guest_exports::MEMORY))?;
        let image = Arc::new(crate::wasm_sandbox::image::MemoryLayer::from_dense(
            memory.data(&store),
        ));
        let memory_pages = memory.size(&store) as u32;

        let mut mut_globals = Vec::with_capacity(mut_names.len());
        for name in &mut_names {
            let g = inst
                .get_global(&mut store, name)
                .with_context(|| format!("exported mutable global `{name}` vanished"))?;
            let v = g.get(&mut store);
            mut_globals.push(crate::wasm_sandbox::image::TemplateGlobal {
                name: name.clone(),
                value: state::GlobalValue::of(v, &store)?,
            });
        }

        let mut tables = Vec::with_capacity(table_names.len());
        let mut table_nullness = Vec::with_capacity(table_names.len());
        for name in &table_names {
            let t = inst
                .get_table(&mut store, name)
                .with_context(|| format!("exported table `{name}` vanished"))?;
            let size = t.size(&store);
            let mut nulls = Vec::with_capacity(size as usize);
            for i in 0..size {
                nulls.push(match t.get(&mut store, i) {
                    Some(wasmtime::Ref::Func(f)) => f.is_some(),
                    Some(wasmtime::Ref::Extern(e)) => e.is_some(),
                    Some(_) => true,
                    None => false,
                });
            }
            tables.push(crate::wasm_sandbox::image::TemplateTable {
                name: name.clone(),
                elements: size,
            });
            table_nullness.push(nulls);
        }

        let has_initialize = inst
            .get_func(&mut store, guest_exports::INITIALIZE)
            .is_some();
        drop(store);

        Ok(TemplateImage {
            hash,
            abi_rev: isoplane_contracts::guest::ABI_REV,
            inner: Arc::new(ImageBacking {
                retained_storage: Vec::new(),
                #[cfg(target_os = "linux")]
                initialization_layer: None,
                activation_prefetch: None,
                application_files: crate::wasm_sandbox::GuestFileSystem::default(),
                filesystem_files: self.inner.cfg.platform_files.clone(),
                native: Arc::new(crate::wasm_sandbox::image::format::native::SharedNative {
                    module,
                }),
                image,
                memory_pages,
                prepared_resources: Default::default(),
                mut_globals,
                tables,
                table_nullness,
                has_initialize,
                failed_storage: Default::default(),
                prepared_hash: None,
                #[cfg(target_os = "linux")]
                layer_source: None,
            }),
        })
    }
}

/// Where one template's two artifact files live.
#[derive(Debug, Clone)]
pub struct ArtifactPaths {
    pub meta: std::path::PathBuf,
    pub cwasm: std::path::PathBuf,
}

impl ArtifactPaths {
    pub fn new(dir: &std::path::Path, key: &str) -> Self {
        ArtifactPaths {
            meta: dir.join(format!("{key}.meta")),
            cwasm: dir.join(format!("{key}.cwasm")),
        }
    }
}

/// Write to a temporary name and rename, so a reader that maps the file sees
/// the whole file or no file. A half-written `.cwasm` faults inside guest code
/// rather than failing to load.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    if matches_existing_artifact(path, bytes)? {
        return Ok(());
    }
    let parent = path
        .parent()
        .context("compiled artifact has no parent directory")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating private artifact file in {}", parent.display()))?;
    temporary
        .write_all(bytes)
        .with_context(|| format!("writing artifact {}", path.display()))?;
    match publish_staged_artifact(temporary.into_temp_path(), path) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            // Windows also reports access denied when another writer publishes
            // an artifact that a reader maps before this rename.
            if !matches_existing_artifact(path, bytes)? {
                return Err(error)
                    .with_context(|| format!("publishing artifact {}", path.display()));
            }
        }
        Err(error) => {
            return Err(error).with_context(|| format!("publishing artifact {}", path.display()));
        }
    }
    Ok(())
}

/// Publishes a staged artifact without replacing an existing destination.
/// Returns a filesystem error if publication fails, including when the destination exists.
pub fn publish_staged_artifact(
    temporary: tempfile::TempPath,
    path: &std::path::Path,
) -> std::io::Result<()> {
    publish_noclobber(temporary, path, |temporary, path| {
        temporary.persist_noclobber(path)
    })
}

/// Give `temporary` the name `path` unless something already has it, which
/// fails with `AlreadyExists`. Apple's SMB and NFS clients reject the
/// exclusive rename; NFS still supports hard links, which also refuse an
/// existing name.
fn publish_noclobber(
    temporary: tempfile::TempPath,
    path: &std::path::Path,
    rename_noclobber: impl FnOnce(
        tempfile::TempPath,
        &std::path::Path,
    ) -> std::result::Result<(), tempfile::PathPersistError>,
) -> std::io::Result<()> {
    match rename_noclobber(temporary, path) {
        Ok(()) => Ok(()),
        Err(error) if exclusive_rename_unsupported(&error.error) => {
            std::fs::hard_link(&error.path, path)?;
            if let Err(cleanup) = error.path.close() {
                // The artifact is already published under its final name; the
                // stray temporary name costs only space.
                tracing::warn!(
                    artifact = %path.display(),
                    error = %cleanup,
                    "published artifact left its temporary name behind"
                );
            }
            Ok(())
        }
        Err(error) => Err(error.error),
    }
}

fn exclusive_rename_unsupported(error: &std::io::Error) -> bool {
    // std maps EOPNOTSUPP to `Unsupported` but not Apple's distinct ENOTSUP.
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOTSUP) {
        return true;
    }
    error.kind() == std::io::ErrorKind::Unsupported
}

fn matches_existing_artifact(path: &std::path::Path, bytes: &[u8]) -> Result<bool> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("opening artifact {}", path.display()))
        }
    };
    let digest = blake3::Hasher::new()
        .update_reader(file)
        .with_context(|| format!("reading existing artifact {}", path.display()))?
        .finalize();
    if digest != blake3::hash(bytes) {
        bail!(
            "existing compiled artifact {} has different contents",
            path.display()
        );
    }
    Ok(true)
}

/// Bindings for the probe instantiation in `finish_template`. Records that
/// an import was called so the template can be refused; reading the image
/// must have no side effects.
struct DenyAll {
    called: Arc<AtomicBool>,
}

impl PlatformServices for DenyAll {
    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn call_future(&mut self, _call: GuestImport<'_>) -> u64 {
        self.called.store(true, Ordering::Relaxed);
        0
    }
    fn call_sync(&mut self, _call: GuestImport<'_>) -> i64 {
        self.called.store(true, Ordering::Relaxed);
        0
    }
    fn slice_clock_ms(&self) -> u64 {
        0
    }
}

/// A compiler-owned cache whose native-code provenance was established by host composition.
/// Entries are keyed by exact portable bytes and the consuming engine's compatibility profile.
pub struct CompilationCache {
    directory: std::path::PathBuf,
}

impl CompilationCache {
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
    /// The directory must contain only artifacts written by trusted calls to
    /// `WasmSandbox::precompile_to_files` for their content-addressed keys. All writers
    /// must retain that rule, keep the resolved directory path under trusted ownership,
    /// and replace files atomically; replacing bytes in place
    /// while an entry is mapped can cause process faults or native-code substitution.
    pub unsafe fn from_trusted_directory(directory: std::path::PathBuf) -> Result<Self> {
        Self::create_directory(&directory)?;
        check_cache_path(&directory, true)?;
        Ok(Self {
            directory: directory
                .canonicalize()
                .context("resolving compiler-owned cache")?,
        })
    }

    /// Load a compiled input, compiling it on a miss.
    pub fn load(&self, engine: &WasmSandbox, wasm: &[u8]) -> Result<LoadedTemplate> {
        check_cache_path(&self.directory, true)?;
        let paths = ArtifactPaths::new(&self.directory, &engine.artifact_key(wasm));
        for path in [&paths.meta, &paths.cwasm] {
            match std::fs::symlink_metadata(path) {
                Ok(_) => check_cache_path(path, false)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("examining cache entry {}", path.display()))
                }
            }
        }
        // SAFETY: construction established trusted compiler provenance and immutable mapped inodes
        // for this directory; this method writes only through the same atomic compiler path.
        unsafe { engine.load_mapped(wasm, &self.directory) }
    }
}

fn check_cache_path(path: &std::path::Path, directory: bool) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("examining compiler-owned cache {}", path.display()))?;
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
    use std::io::Write;

    #[test]
    fn an_old_abi_cache_entry_cannot_block_compilation_for_the_current_abi() {
        let directory = tempfile::tempdir().expect("private compiler cache");
        let cache_directory = directory.path().join("cache");
        CompilationCache::create_directory(&cache_directory).expect("private cache directory");
        let engine = WasmSandbox::new(crate::wasm_sandbox::SandboxProfile {
            pooling: false,
            ..Default::default()
        })
        .expect("test engine");
        let wasm = wat::parse_str("(module (memory (export \"memory\") 1))")
            .expect("portable test module");
        let PrecompiledTemplate {
            meta,
            cwasm: native,
        } = engine.precompile(&wasm).expect("local compilation");
        let mut metadata: crate::wasm_sandbox::image::ArtifactMeta =
            postcard::from_bytes(&meta).unwrap();
        metadata.abi_rev = isoplane_contracts::guest::ABI_REV - 1;
        let previous = postcard::to_allocvec(&metadata).unwrap();
        let unversioned_key = format!(
            "{}-{}",
            ModuleHash::of(&wasm).hex(),
            engine.inner.fingerprint
        );
        let old = ArtifactPaths::new(&cache_directory, &unversioned_key);
        write_atomic(&old.meta, &previous).expect("old ABI metadata");
        write_atomic(&old.cwasm, &native).expect("local native bytes");
        // SAFETY: the fixture's native bytes come only from the local compiler;
        // only its compatibility metadata is deliberately marked obsolete.
        let cache = unsafe { CompilationCache::from_trusted_directory(cache_directory) }
            .expect("owned cache");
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

    fn unsupported_exclusive_rename(
        temporary: tempfile::TempPath,
        _path: &std::path::Path,
    ) -> std::result::Result<(), tempfile::PathPersistError> {
        #[cfg(unix)]
        let error = std::io::Error::from_raw_os_error(libc::ENOTSUP);
        #[cfg(not(unix))]
        let error = std::io::Error::from(std::io::ErrorKind::Unsupported);
        Err(tempfile::PathPersistError {
            error,
            path: temporary,
        })
    }

    fn temporary_holding(directory: &std::path::Path, bytes: &[u8]) -> tempfile::TempPath {
        let mut file = tempfile::NamedTempFile::new_in(directory).expect("create temporary file");
        file.write_all(bytes).expect("write temporary file");
        file.into_temp_path()
    }

    #[test]
    fn without_exclusive_rename_publication_links_and_never_replaces_an_artifact() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("artifact.meta");

        let first = temporary_holding(directory.path(), b"first");
        let first_name = first.to_path_buf();
        publish_noclobber(first, &path, unsupported_exclusive_rename).expect("publish first");
        assert_eq!(std::fs::read(&path).expect("read artifact"), b"first");
        assert!(!first_name.exists(), "temporary name should be removed");

        let second = temporary_holding(directory.path(), b"second");
        let error = publish_noclobber(second, &path, unsupported_exclusive_rename)
            .expect_err("an existing artifact must not be replaced");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).expect("read artifact"), b"first");
    }
}
