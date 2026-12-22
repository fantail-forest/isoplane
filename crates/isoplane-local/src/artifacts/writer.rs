//! Private publication for installations and reusable development images.
//! Only the installation writer can bind a receipt or install a release.

#[cfg(unix)]
mod installation;
#[cfg(all(unix, test))]
pub(crate) use installation::new_publication;
#[cfg(unix)]
pub(super) use installation::ArtifactWriter;
#[cfg(unix)]
pub(crate) use installation::SealTarget;

use super::failure::{read_error, storage};
use isoplane_providers::artifact_manager::ArtifactError;
#[cfg(unix)]
use isoplane_sandbox::wasm_sandbox::PreparedFile;
use isoplane_sandbox::wasm_sandbox::PreparedTemplate;
use std::{fs, io::Write, path::Path};

/// The caller holds the exclusive claim for this location. Only a complete
/// image becomes visible. On Windows there is no directory flush and the
/// read-only file attribute would prevent retirement, so flush only files.
pub(super) fn write_image(
    product: &PreparedTemplate,
    directory: &Path,
) -> Result<(), ArtifactError> {
    let parent = directory.parent().ok_or(ArtifactError::Corrupt)?;
    fs::create_dir_all(parent).map_err(storage)?;
    if directory.exists() {
        return Err(ArtifactError::Corrupt);
    }
    #[cfg(unix)]
    let staging = {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
    };
    #[cfg(not(unix))]
    let staging = tempfile::tempdir_in(parent);
    let staging = staging.map_err(storage)?;
    for part in product.files().map_err(read_error)? {
        let mut file =
            fs::File::create_new(staging.path().join(part.file_name())).map_err(storage)?;
        file.write_all(part.bytes()).map_err(storage)?;
        #[cfg(unix)]
        #[expect(
            clippy::disallowed_methods,
            reason = "the writer owns the permissions of its new private payloads"
        )]
        if matches!(part, PreparedFile::Payload(..)) {
            let mut permissions = file.metadata().map_err(storage)?.permissions();
            permissions.set_readonly(true);
            file.set_permissions(permissions).map_err(storage)?;
        }
        file.sync_all().map_err(storage)?;
    }
    #[cfg(unix)]
    crate::protected::sync_directory(staging.path()).map_err(|_| ArtifactError::Storage)?;
    fs::rename(staging.path(), directory).map_err(storage)?;
    #[cfg(unix)]
    crate::protected::sync_directory(parent).map_err(|_| ArtifactError::Storage)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use isoplane_sandbox::wasm_sandbox::{
        GuestFiles, PreparedIdentity, PreparedPayload, SandboxProfile, WasmSandbox,
    };

    #[test]
    fn mapped_publication_marks_payloads_read_only() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let engine = WasmSandbox::new(SandboxProfile {
            max_instances: 4,
            ..Default::default()
        })
        .expect("engine");
        let wasm = wat::parse_str(
            r#"(module (memory (export "memory") 1) (data (i32.const 7) "held inode"))"#,
        )
        .expect("wasm");
        let identity = PreparedIdentity {
            input_hash: [7; 32],
            runtime_profile: [8; 32],
            initialization_hash: [3; 32],
        };
        let product = engine
            .prepare_template_with_files(&wasm, identity, GuestFiles::default())
            .expect("prepare");
        let version = directory.path().join("version");
        write_image(&product, &version).expect("mapped publication");
        for payload in [
            PreparedPayload::Native,
            PreparedPayload::Baseline,
            PreparedPayload::State,
        ] {
            let name = payload.file_name();
            assert!(
                fs::metadata(version.join(name))
                    .expect("metadata")
                    .permissions()
                    .readonly(),
                "mapped {name} must discourage accidental writes"
            );
        }
    }
}
