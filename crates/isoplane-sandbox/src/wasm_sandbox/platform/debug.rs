//! A debugger can keep a synchronous poll open across readiness changes.
//! The session can interrupt a wait independently of the store permit.
use super::NativeRequest::Handle;
use super::{NativeRequest, Services};
use crate::wasm_sandbox::network::SocketOperation;
use crate::wasm_sandbox::resources::HandleRequest;
use isoplane_contracts::guest::native_io::{Error, ResourceHandle, Response};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const READINESS_INTERVAL: Duration = Duration::from_millis(1);

/// A session may interrupt its own waits without access to native handles.
pub struct DebugStop(Arc<AtomicBool>);

impl DebugStop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Clone, Default)]
pub(in crate::wasm_sandbox) struct DebugWait(Arc<AtomicBool>);

impl DebugWait {
    pub(in crate::wasm_sandbox) fn interrupt(&self) -> DebugStop {
        DebugStop(self.0.clone())
    }

    pub(in crate::wasm_sandbox) fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub(super) fn native_io(
        &self,
        services: &mut Services,
        request: NativeRequest,
    ) -> Result<Response, Error> {
        match &request {
            Handle(HandleRequest::Poll(handles)) => self.poll(services, handles),
            NativeRequest::Socket(SocketOperation::Read { length, .. }) if length.0 != 0 => {
                let result = services.native_io(request)?;
                // A paused guest probes for debugger commands without blocking.
                // Let the adapter and reactor run between empty probes.
                if matches!(&result, Response::Bytes(chunk) if chunk.is_empty()) {
                    std::thread::yield_now();
                }
                Ok(result)
            }
            _ => services.native_io(request),
        }
    }

    fn poll(&self, services: &mut Services, handles: &[ResourceHandle]) -> Result<Response, Error> {
        if handles.is_empty() {
            return Err(Error::Unsupported(
                "local debugger cannot wait on an empty poll set",
            ));
        }
        // The Wasm epoch watchdog cannot interrupt a synchronous host
        // wait. The debug session has an independent finite backstop.
        let started = std::time::Instant::now();
        let limit = Duration::from_millis(u64::from(crate::wasm_sandbox::api::DEBUG_BUDGET_MS));
        let mut waited = false;
        loop {
            if started.elapsed() >= limit {
                return Err(Error::Unsupported("local debugger readiness timed out"));
            }
            if self.stopped() {
                return Err(Error::Unsupported("local debugger session stopped"));
            }
            // Hold the clock fixed on the initial pass. If a timer were
            // reported ready before the guest could see it was due, it
            // could keep rearming it. Each retry after sleeping advances
            // local time so that timers can eventually become ready.
            if waited {
                services.begin_slice();
            }
            let mut ready = Vec::new();
            for (index, handle) in handles.iter().enumerate() {
                match services.native_io(Handle(HandleRequest::Ready(*handle)))? {
                    Response::Ready(true) => {
                        ready.push(u32::try_from(index).map_err(|_| Error::ResourceLimit)?)
                    }
                    Response::Ready(false) => {}
                    _ => {
                        return Err(Error::Unsupported(
                            "invalid local debugger readiness response",
                        ))
                    }
                }
            }
            if !ready.is_empty() {
                return Ok(Response::ReadyIndexes(ready));
            }
            std::thread::park_timeout(READINESS_INTERVAL);
            waited = true;
        }
    }
}

#[cfg(test)]
mod tests;
