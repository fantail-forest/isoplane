//! Measurements belong to the immutable portable bytes. Only admission
//! can use them to issue evidence for one particular engine.
use super::{inspect, Inspection, ModuleProfile, Phase, Refusal};
use crate::wasm_sandbox::ModuleHash;
use std::sync::{Arc, OnceLock};

/// Clones of the input share the exact bytes and the work of inspecting them.
#[derive(Clone)]
pub struct ModuleInput(Arc<Source>);

struct Source {
    wasm: Arc<[u8]>,
    digest: ModuleHash,
    checked: OnceLock<(ModuleProfile, Phase, Arc<Inspection>)>,
    #[cfg(feature = "rust-guests")]
    compressed: OnceLock<u64>,
}

impl From<Arc<[u8]>> for ModuleInput {
    fn from(wasm: Arc<[u8]>) -> Self {
        Self(Arc::new(Source {
            digest: ModuleHash::of(&wasm),
            wasm,
            checked: OnceLock::new(),
            #[cfg(feature = "rust-guests")]
            compressed: OnceLock::new(),
        }))
    }
}

impl ModuleInput {
    pub fn new(wasm: &[u8]) -> Self {
        Self::from(Arc::<[u8]>::from(wasm))
    }

    pub fn wasm(&self) -> &[u8] {
        &self.0.wasm
    }

    pub fn digest(&self) -> ModuleHash {
        self.0.digest
    }

    /// Retain at most one successful source inspection across staging and
    /// preparation. A different policy or purpose requires a fresh scan.
    /// Engine capacity and the instrumented executable are checked separately.
    pub(super) fn inspect(
        &self,
        profile: &ModuleProfile,
        phase: Phase,
    ) -> Result<Arc<Inspection>, Refusal> {
        match self.0.checked.get() {
            Some((bound, mode, facts)) if bound == profile && *mode == phase => Ok(facts.clone()),
            _ => {
                let facts = Arc::new(inspect(self.wasm(), profile, phase)?);
                self.0
                    .checked
                    .get_or_init(|| (profile.clone(), phase, facts.clone()));
                Ok(facts)
            }
        }
    }

    /// Only the measurement belongs to the immutable bytes. Every
    /// admission compares it with that deployment's own ceiling.
    #[cfg(feature = "rust-guests")]
    pub(super) fn compressed_size(&self) -> Result<u64, std::io::Error> {
        if let Some(size) = self.0.compressed.get() {
            return Ok(*size);
        }
        let size = zstd::encode_all(self.wasm(), 19)?.len() as u64;
        Ok(*self.0.compressed.get_or_init(|| size))
    }
}
