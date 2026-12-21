use super::*;
use crate::wasm_sandbox::image::ReloadedTemplateDiffers;
use crate::wasm_sandbox::{platform::PlatformServices, SandboxProfile};

struct Unused;

impl PlatformServices for Unused {
    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn call_future(
        &mut self,
        _: crate::wasm_sandbox::platform::GuestImport<'_>,
    ) -> Option<isoplane_contracts::identity::OperationId> {
        panic!("a refused activation must not run the guest")
    }

    fn call_sync(&mut self, _: crate::wasm_sandbox::platform::GuestImport<'_>) -> i64 {
        panic!("a refused activation must not run the guest")
    }

    fn slice_clock_ms(&self) -> u64 {
        0
    }
}

fn guest(marker: i32) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module
        (memory (export "memory") 1)
        (data (i32.const 64) "\{marker:02x}")
        (func (export "isoplane_alloc") (param i32 i32) (result i32) (i32.const 0))
        (func (export "isoplane_handle") (param i32 i32) (result i64) (i64.const 0))
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) (i64.const 0)))"#
    ))
    .expect("guest must parse")
}

#[test]
fn a_reload_that_yields_a_different_template_is_refused() {
    use crate::wasm_sandbox::image::format::PreparedIdentity;
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 2,
            max_memory_bytes: 2 << 20,
            guard_size_bytes: 64 << 20,
            ..SandboxProfile::default()
        })
        .expect("engine must initialize"),
    );
    let identity = PreparedIdentity {
        input_hash: [1; 32],
        runtime_profile: [2; 32],
        initialization_hash: [3; 32],
    };

    let directory = tempfile::tempdir().expect("artifact directory");
    let path = directory.path().join("version");
    engine
        .prepare_template_with_files(
            &guest(1),
            identity,
            crate::wasm_sandbox::GuestFiles::default(),
        )
        .expect("prepare")
        .publish(&path)
        .expect("publish");
    // SAFETY: this engine compiled the artifact into this private directory.
    // Native code and state stay unchanged. Only whole baseline pages are
    // lost; the Linux read watch contains that fault and marks the template
    // failed before any guest execution below.
    let template = unsafe {
        engine.restore_image(
            &path,
            crate::wasm_sandbox::ImageSelection::Inputs {
                identity,
                base: None,
            },
            &[],
        )
    }
    .expect("map the template");
    isoplane_test_support::mapped_backing::truncate(&path.join("baseline.bin"));
    template
        .fixture()
        .memory_image_arc()
        .page_eq(0, &[0; crate::wasm_sandbox::image::IMAGE_PAGE_BYTES]);
    assert!(
        template.storage_failed(),
        "the fixture must fail the template's storage"
    );
    let other = engine.clone();
    let activator = ActivationImage {
        runtime: engine.stores().clone(),
        source: PublishedImage::fixture(
            template.into_fixture(),
            Revision::new("reloaded", "v1"),
            Some(crate::wasm_sandbox::ImageSource {
                revalidate: Box::new(|| Ok(())),
                reload: Box::new(move || {
                    other
                        .load_template(&guest(2))
                        .map_err(|_| isoplane_providers::artifact_manager::ArtifactError::Corrupt)
                }),
            }),
        ),
    };
    let refused = match activator.activate(Box::new(Unused)) {
        Ok(_) => panic!("a reload must not swap in another module's template"),
        Err(error) => error,
    };
    assert!(
        refused.is::<ReloadedTemplateDiffers>(),
        "the refusal must name the mismatched reload: {refused:#}"
    );
    assert!(activator.activate(Box::new(Unused)).is_err());
}
