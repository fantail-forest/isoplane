pub fn files(name: &str) -> isoplane_sandbox::wasm_sandbox::GuestFileSystem {
    isoplane_sandbox::wasm_sandbox::GuestFileSystem::new(
        isoplane_fixtures::managed_probe(name)
            .into_iter()
            .map(|file| isoplane_sandbox::wasm_sandbox::GuestFile {
                path: file.path,
                bytes: file.bytes.into(),
                modified_ns: 0,
            })
            .collect(),
    )
    .expect("valid managed fixture files")
}
