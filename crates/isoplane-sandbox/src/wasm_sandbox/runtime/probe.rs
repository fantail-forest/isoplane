//! Instantiate an empty module to inspect its data segments. No serving
//! or initialization platform can enter the probe.
use super::{StoreRuntime, StoreState};
use crate::wasm_sandbox::image::format::native::LinkedModule;
use crate::wasm_sandbox::{GuestImport, PlatformServices, Result};
use anyhow::{bail, Context};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use wasmtime::{Instance, Store};

impl StoreRuntime {
    pub(in crate::wasm_sandbox) fn probe(
        &self,
        native: &LinkedModule,
    ) -> Result<(Store<StoreState>, Instance)> {
        let called_import = Arc::new(AtomicBool::new(false));
        let mut state = StoreState::new(
            Box::new(DenyAll {
                called: called_import.clone(),
            }),
            &self.profile,
        );
        state.clock_ms = 0;
        let mut store = Store::new(&self.engine, state);
        store.limiter(|data| &mut data.limits);
        store.set_epoch_deadline(u64::MAX / 2);
        let instance = native
            .instantiate(&mut store)
            .map_err(anyhow::Error::from)
            .context("instantiating the template to read its pre-initialized image")?;
        if called_import.load(Ordering::Relaxed) {
            bail!(
                "template instantiation called a host import; a template whose start function \
                 reaches the host would bake one host response into every instance"
            );
        }

        Ok((store, instance))
    }
}

/// Bindings for the probe instantiation during image inspection. Records that
/// an import was called so the template can be refused; reading the image
/// must have no side effects.
struct DenyAll {
    called: Arc<AtomicBool>,
}

impl PlatformServices for DenyAll {
    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn call_future(
        &mut self,
        _call: GuestImport<'_>,
    ) -> Option<isoplane_contracts::identity::OperationId> {
        self.called.store(true, Ordering::Relaxed);
        None
    }
    fn call_sync(&mut self, _call: GuestImport<'_>) -> i64 {
        self.called.store(true, Ordering::Relaxed);
        0
    }
    fn slice_clock_ms(&self) -> u64 {
        0
    }
}
