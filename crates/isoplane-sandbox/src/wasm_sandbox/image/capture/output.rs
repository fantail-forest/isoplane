use super::{CaptureError, RestoredImage, VerifiedCapture};
use serde::{Deserialize, Serialize};
use std::time::Instant;

/// What initialization observed.
#[derive(Clone, Serialize, Deserialize)]
pub struct PreparationStatistics {
    /// Preparation occupancy across compilation, initialization and verification, excluding idle I/O waits.
    pub preparation_occupancy_ns: u64,
    /// Runtime capabilities initialization was answered.
    pub pal_calls: Vec<isoplane_contracts::lifecycle::CapabilityCount>,
    /// Bounded log output from initialization.
    pub logs: Vec<String>,
    /// Whether preparation compiled the submitted module rather than reusing the supplied cache's compilation.
    pub compiled: bool,
}

/// Complete preparation output and the actual work recorded by its producer.
#[derive(Clone)]
pub struct CaptureOutput {
    /// What initialization observed and the replay state it leaves.
    pub initialized: PreparationStatistics,
    /// Initialization, compilation and state-verification wall time.
    pub preinit_ms: f64,
    /// Native, memory, state and manifest encoding, excluding the restore check.
    pub prepared_encoding_ms: f64,
    prepared: super::PreparedTemplate,
    manifest_sha256: [u8; 32],
}

impl CaptureOutput {
    /// The digest of the verified manifest, including native and state
    /// payload hashes. Only capture can supply this identity.
    pub fn manifest_sha256(&self) -> [u8; 32] {
        self.manifest_sha256
    }

    pub(in crate::wasm_sandbox) fn prepared(&self) -> &super::PreparedTemplate {
        &self.prepared
    }

    /// Pack the complete image only when the provider needs a single buffer.
    pub fn prepared_bytes(&self) -> Result<&[u8], crate::wasm_sandbox::PreparedError> {
        self.prepared.packet()
    }
}

impl VerifiedCapture {
    /// Consume the verified object once. The caller owns the occupied
    /// intervals and does not include the time it spent waiting for IO.
    pub fn encode(
        self,
        start: Instant,
        occupied_ns: u64,
        compiled: bool,
    ) -> Result<(CaptureOutput, RestoredImage), CaptureError> {
        // Capture encodes the files before checking an independent restore.
        // Charge that interval exactly once, to the encoding stage.
        let preinit_ms = start.elapsed().saturating_sub(self.encoding).as_secs_f64() * 1000.0;
        let encoding = Instant::now();
        let manifest_sha256 = self
            .prepared
            .manifest_sha256()
            .map_err(|error| CaptureError::Artifact(error.into()))?;
        let prepared_encoding_ms = (self.encoding + encoding.elapsed()).as_secs_f64() * 1000.0;
        let output = CaptureOutput {
            initialized: PreparationStatistics {
                preparation_occupancy_ns: occupied_ns,
                pal_calls: self.pal_calls,
                logs: self.logs,
                compiled,
            },
            preinit_ms,
            prepared_encoding_ms,
            prepared: self.prepared,
            manifest_sha256,
        };
        Ok((output, self.restored))
    }
}
