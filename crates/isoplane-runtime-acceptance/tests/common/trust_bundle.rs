use std::hash::{Hash, Hasher};

use isoplane_sandbox::wasm_sandbox::{GuestFile, GuestFileSystem};

/// Where every guest finds the platform's root bundle.
pub const BUNDLE_PATH: &str = "/etc/ssl/certs/ca-certificates.crt";

/// The PEM roots concatenated, with a timestamp derived from the content so
/// any change, a rollback included, is a change the guest's store provider
/// sees.
pub fn bundle(roots: &[&str]) -> GuestFileSystem {
    let pem: String = roots.concat();
    let mut hasher = std::hash::DefaultHasher::new();
    pem.hash(&mut hasher);
    GuestFileSystem::new(vec![GuestFile {
        path: BUNDLE_PATH.into(),
        bytes: pem.into_bytes().into(),
        modified_ns: hasher.finish() % 1_000_000_000_000,
    }])
    .expect("the bundle's path is one absolute file")
}
