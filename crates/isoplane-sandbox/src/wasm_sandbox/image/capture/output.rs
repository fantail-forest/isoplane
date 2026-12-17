use super::{CaptureError, TemplateImage, VerifiedCapture};
use serde::{Deserialize, Serialize};
use std::time::Instant;

/// What initialization observed.
#[derive(Serialize, Deserialize)]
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
pub struct CaptureOutput {
    /// What initialization observed and the replay state it leaves.
    pub initialized: PreparationStatistics,
    /// Initialization, compilation and state-verification wall time.
    pub preinit_ms: f64,
    /// Native output encoding.
    pub compile_ms: f64,
    prepared: Vec<u8>,
}

impl CaptureOutput {
    /// Verify the encoded capture for its target and exact baseline. No
    /// caller can substitute uploaded bytes for this private transport.
    pub fn decode(
        &self,
        engine: &crate::wasm_sandbox::WasmSandbox,
        expected: super::PreparedIdentity,
        baseline: Option<&TemplateImage>,
    ) -> Result<super::PreparedTemplate, crate::wasm_sandbox::image::format::PreparedError> {
        // SAFETY: only VerifiedCapture::encode can construct this immutable
        // buffer. Its native bytes come from the sandbox's compiled module.
        unsafe {
            match baseline {
                Some(base) => engine.decode_builder_output_over(base, &self.prepared, expected),
                None => engine.decode_builder_output(&self.prepared, expected),
            }
        }
    }

    /// Native and explicit-state transport for the matching engine's trusted decoder.
    pub fn prepared_bytes(&self) -> &[u8] {
        &self.prepared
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
    ) -> Result<(CaptureOutput, TemplateImage), CaptureError> {
        let preinit_ms = start.elapsed().as_secs_f64() * 1000.0;
        let encoding = Instant::now();
        let prepared = self
            .prepared
            .encode_builder_output()
            .map_err(|error| CaptureError::Artifact(error.into()))?;
        let compile_ms = encoding.elapsed().as_secs_f64() * 1000.0;
        let output = CaptureOutput {
            initialized: PreparationStatistics {
                preparation_occupancy_ns: occupied_ns,
                pal_calls: self.pal_calls,
                logs: self.logs,
                compiled,
            },
            preinit_ms,
            compile_ms,
            prepared,
        };
        Ok((output, self.restored))
    }
}
