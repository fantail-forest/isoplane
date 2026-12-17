use isoplane_runtime_build::compilation_cache::Compilation;

use super::Project;

/// A runtime baseline, and whether obtaining it compiled the runtime.
struct CachedBaseline {
    baseline: isoplane_sandbox::wasm_sandbox::image::runtime::RuntimeImage,
    compilation: Compilation,
}

/// A project's application as a template over its runtime baseline.
struct LayeredApplication {
    template: isoplane_sandbox::wasm_sandbox::TemplateImage,
    /// Whether an earlier preparation's published layer was loaded, rather than one prepared now.
    reused: bool,
}

/// The runtime baseline a session's package preparations reuse. Clones share it.
#[derive(Clone, Default)]
pub struct Baselines {
    current: std::sync::Arc<
        parking_lot::Mutex<Option<isoplane_sandbox::wasm_sandbox::image::runtime::RuntimeImage>>,
    >,
}

impl Baselines {
    /// Prepares `project`'s application package as a layer over the runtime
    /// `wasm`. The baseline is the one the session holds for the same
    /// runtime, engine and limits, else the one published in the runtime
    /// cache, else prepared and published now. `admit` runs only in that
    /// last case, since any other baseline came from the same admitted
    /// module.
    pub(super) fn prepare(
        &self,
        project: &Project,
        wasm: &[u8],
        settings: &[u8],
        version: &str,
        admit: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<super::Prepared> {
        let request = request(project, wasm, settings)?;
        let wanted = request.baseline();
        let identity = wanted.source.identity()?;
        let mut current = self.current.lock();
        let CachedBaseline {
            baseline,
            compilation,
        } = match current.as_ref() {
            Some(held) if held.identity() == identity => CachedBaseline {
                baseline: held.clone(),
                compilation: Compilation::Reused,
            },
            _ => {
                let published = published(project, &wanted, admit)?;
                *current = Some(published.baseline.clone());
                published
            }
        };
        drop(current);
        let LayeredApplication {
            mut template,
            reused,
        } = application(project, &baseline, &request)?;
        template.retain_storage(std::sync::Arc::new(baseline.clone()));
        tracing::info!(
            compiled = compilation.compiled(),
            reused,
            "local preparation over the runtime baseline ready"
        );
        let module = isoplane_contracts::identity::Revision::new(&project.manifest.name, version);
        let activator =
            std::sync::Arc::new(isoplane_sandbox::wasm_sandbox::image::ActivationImage::new(
                std::sync::Arc::clone(baseline.engine()),
                template,
                module,
            ));
        Ok(super::Prepared {
            activator: super::PreparedActivator::Ordinary(activator),
            runtime: project.runtime_profile.clone(),
            manifest: project.manifest.clone(),
            tenant: project.tenant(),
            version: version.to_string(),
        })
    }
}

/// Publishes the runtime baseline for `wasm` in the runtime cache, as the
/// first preparation of a package on it would, and returns whether that
/// compiled the runtime. `admit` runs only when it did.
pub(super) fn prepare_runtime(
    project: &Project,
    wasm: &[u8],
    admit: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Compilation> {
    // A baseline's identity leaves out the application's settings and version.
    let request = request(project, wasm, b"{}")?;
    Ok(published(project, &request.baseline(), admit)?.compilation)
}

/// The project's application, loaded over `baseline` from the layer a
/// previous preparation published for the same identity, or prepared now and
/// published for the next one. Every other
/// layer of the project is removed: one with another identity holds an
/// application, or settings, the project no longer has.
fn application(
    project: &Project,
    baseline: &isoplane_sandbox::wasm_sandbox::image::runtime::RuntimeImage,
    request: &isoplane_prepare::BuildRequest,
) -> anyhow::Result<LayeredApplication> {
    let layers = application_layers(project)?;
    let identity = request.identity()?;
    let name = identity_name(&identity);
    let directory = layers.directory().join(&name);
    let engine = baseline.engine();
    // SAFETY: the directory lies in the project's private cache, under a lease this
    // preparation holds. Only `publish_application` writes controlled local compiler output
    // there, publishing each layer
    // atomically as files that nothing rewrites while a template maps them.
    let loaded =
        unsafe { engine.load_prepared_over(baseline.template(), &directory, identity, &[]) };
    let (mut template, reused) = match loaded {
        Ok(template) => {
            tracing::info!(path = %directory.display(), "reusing the prepared application");
            (template, true)
        }
        Err(error) => {
            if directory.exists() {
                tracing::warn!(path = %directory.display(), %error, "preparing the application again");
                std::fs::remove_dir_all(&directory)?;
            }
            let application = request.over(baseline, layers.directory())?;
            publish_application(
                engine,
                baseline.template(),
                &application,
                identity,
                &directory,
            );
            (application.template, false)
        }
    };
    remove_other_layers(layers.directory(), &name);
    template.retain_storage(layers);
    Ok(LayeredApplication { template, reused })
}

/// Publishes a freshly prepared layer for the next preparation. A failure
/// costs only that reuse, so it is reported and the session goes on.
fn publish_application(
    engine: &isoplane_sandbox::wasm_sandbox::WasmSandbox,
    base: &isoplane_sandbox::wasm_sandbox::TemplateImage,
    application: &isoplane_prepare::PreparedApplication,
    identity: isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    directory: &std::path::Path,
) {
    // SAFETY: `application preparation` produced these bytes in this process.
    let published = unsafe {
        engine.decode_builder_output_over(base, application.product.prepared_bytes(), identity)
    }
    .and_then(|product| product.publish(directory));
    match published {
        Ok(_) => {}
        // Another session of the project published the same layer first.
        Err(_) if directory.exists() => {}
        Err(error) => {
            tracing::warn!(path = %directory.display(), %error, "the prepared application is not kept for the next session");
        }
    }
}

/// Removes the layers published for other identities. One still mapped by a
/// running session cannot be removed on Windows; the next preparation tries again.
fn remove_other_layers(layers: &std::path::Path, current: &str) {
    let Ok(entries) = std::fs::read_dir(layers) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == current || !is_identity_name(name) {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(path = %entry.path().display(), %error, "an earlier prepared application is not removed yet");
        }
    }
}

/// The project's cache entry for its prepared application layers. Its key
/// does not depend on the runtime or engine, so the layers every version
/// published stay in one place to be checked; a layer that no longer matches
/// is refused when it loads.
fn application_layers(
    project: &Project,
) -> anyhow::Result<
    std::sync::Arc<isoplane_runtime_build::compilation_cache::retention::StorageLease>,
> {
    let storage = isoplane_runtime_build::compilation_cache::retention::Retention::new(
        project.compilation_directory.clone(),
        isoplane_runtime_build::compilation_cache::retention::PROJECT_CACHE_BYTES,
    )?;
    let key = blake3::derive_key("isoplane local application layers v1", &[]);
    Ok(std::sync::Arc::new(storage.lease(
        isoplane_runtime_build::compilation_cache::retention::StorageKey(key),
    )?))
}

fn identity_name(
    identity: &isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
) -> String {
    let mut name = blake3::Hasher::new();
    for part in [
        &identity.input_hash,
        &identity.runtime_profile,
        &identity.initialization_hash,
    ] {
        name.update(part);
    }
    name.finalize().to_hex().to_string()
}

fn is_identity_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn request(
    project: &Project,
    wasm: &[u8],
    settings: &[u8],
) -> anyhow::Result<isoplane_prepare::BuildRequest> {
    let manifest = &project.manifest;
    Ok(isoplane_prepare::BuildRequest {
        engine: super::engine_configuration(project),
        application_files: project.application_files.clone(),
        runtime: project.runtime_profile.clone(),
        memory_limit: manifest.memory_limit(),
        guest_memory_bytes: manifest.guest_memory_bytes,
        validation_limits: manifest.validation_limits,
        initialization: isoplane_prepare::Initialization {
            network: Some(super::initialization_network(project)),
            ..isoplane_prepare::Initialization::new(settings.to_vec())
        },
        module: isoplane_sandbox::wasm_sandbox::api::ModuleInput::new(wasm),
    })
}

/// Where an entry keeps the compiler's own copy of the runtime while its
/// baseline is prepared. A published baseline carries the same code, so the
/// copy is removed then; until then it lets a preparation that was
/// interrupted resume without compiling again.
const COMPILATION: &str = "compilation";

/// The published baseline for `wanted`, loaded from the runtime cache, or
/// prepared after `admit` and published there first. Returns
/// whether preparing it compiled the runtime.
fn published(
    project: &Project,
    wanted: &isoplane_sandbox::wasm_sandbox::image::runtime::BaselineRequest,
    admit: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<CachedBaseline> {
    use isoplane_sandbox::wasm_sandbox::image::runtime::RuntimeImage;
    let identity = wanted.source.identity()?;
    let mut name = blake3::Hasher::new();
    for part in [
        &identity.input_hash,
        &identity.runtime_profile,
        &identity.initialization_hash,
    ] {
        name.update(part);
    }
    let cache = super::runtime_cache(project, name.finalize().as_bytes())?;
    let directory = cache.lease.directory().join("baseline");
    let engine = std::sync::Arc::new(isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
        super::engine_configuration(project),
    )?);
    match load(&engine, &directory, identity) {
        Ok(mut template) => {
            template.retain_storage(cache.lease.clone());
            tracing::info!(path = %directory.display(), "reusing the local runtime baseline");
            return Ok(CachedBaseline {
                baseline: RuntimeImage::loaded(engine, template, wanted)?,
                compilation: Compilation::Reused,
            });
        }
        Err(error) if directory.exists() => {
            tracing::warn!(path = %directory.display(), %error, "preparing the local runtime baseline again");
            std::fs::remove_dir_all(&directory)?;
        }
        Err(_) => {}
    }
    admit()?;
    let compilation = cache.lease.directory().join(COMPILATION);
    // SAFETY: only the compiler writes into this private, leased directory.
    let compiler = unsafe {
        isoplane_runtime_build::compilation_cache::CompilationCache::from_trusted_directory(
            compilation.clone(),
        )
    }?;
    let prepared = isoplane_runtime_build::baseline::BaselinePreparation::new(&compiler)
        .build_blocking(wanted.clone())?;
    let engine = std::sync::Arc::clone(prepared.baseline.engine());
    let compiled = prepared.product.initialized.compiled;
    // SAFETY: BaselinePreparation produced these bytes in this process.
    let product =
        unsafe { engine.decode_builder_output(prepared.product.prepared_bytes(), identity) }?;
    drop(prepared);
    if let Err(error) = product.publish(&directory) {
        // Another session preparing the same baseline published it first.
        if !directory.exists() {
            return Err(error.into());
        }
    }
    let mut template = load(&engine, &directory, identity)?;
    template.retain_storage(cache.lease.clone());
    if let Err(error) = std::fs::remove_dir_all(&compilation) {
        tracing::warn!(path = %compilation.display(), %error, "the runtime's compilation scratch is not removed yet");
    }
    Ok(CachedBaseline {
        baseline: RuntimeImage::loaded(engine, template, wanted)?,
        compilation: match compiled {
            true => Compilation::Compiled,
            false => Compilation::Reused,
        },
    })
}

fn load(
    engine: &isoplane_sandbox::wasm_sandbox::WasmSandbox,
    directory: &std::path::Path,
    identity: isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
) -> Result<
    isoplane_sandbox::wasm_sandbox::TemplateImage,
    isoplane_sandbox::wasm_sandbox::image::format::PreparedError,
> {
    // SAFETY: the directory lies in the user's runtime cache, which
    // `runtime_cache` checked is private. Only `published` writes locally compiled baselines
    // there, publishing each atomically as files that nothing rewrites while
    // a template maps them.
    unsafe { engine.load_prepared(directory, identity, &[]) }
}
