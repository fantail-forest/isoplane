use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

/// Period of the epoch tick while a dispatch is hot.
pub(in crate::wasm_sandbox) const EPOCH_TICK_US: u64 = 200;

/// Increments the engine's epoch while a dispatch is hot. Each tick requests
/// the store's budget and deadline checks, which enter grace and continue the
/// slice or end it. Nothing yields on a tick: wasmtime's epoch-yield needs
/// fibers, which are not compiled in.
pub(in crate::wasm_sandbox) struct Watchdog {
    shared: Arc<Shared>,
    join: Option<std::thread::JoinHandle<()>>,
}

pub(in crate::wasm_sandbox) struct Shared {
    /// Dispatches currently hot in this engine. The ticker runs only while
    /// this is non-zero.
    hot: Mutex<u64>,
    wake: Condvar,
    stop: AtomicBool,
}

impl Shared {
    #[cfg(test)]
    pub(super) fn hot_count(&self) -> u64 {
        *self.hot.lock()
    }

    fn stop(&self) {
        // Synchronize with the idle check so its wait cannot miss this wake.
        let _hot = self.hot.lock();
        self.stop.store(true, Ordering::Release);
        self.wake.notify_all();
    }
}

struct HotSlice<'a>(&'a Shared);

impl Drop for HotSlice<'_> {
    fn drop(&mut self) {
        let mut n = self.0.hot.lock();
        *n -= 1;
    }
}

impl Watchdog {
    /// Count a synchronous turn until the store has disarmed its epoch deadline.
    /// Panic unwinding releases the count even when no report is returned.
    pub(in crate::wasm_sandbox) fn enter(&self) -> impl Drop + '_ {
        let mut n = self.shared.hot.lock();
        *n += 1;
        if *n == 1 {
            self.shared.wake.notify_one();
        }
        HotSlice(&self.shared)
    }

    pub(in crate::wasm_sandbox) fn start(engine: wasmtime::Engine) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            hot: Mutex::new(0),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });

        let s = shared.clone();
        let join = std::thread::Builder::new()
            .name("isoplane-epoch".into())
            .spawn(move || run(engine, s))?;

        Ok(Self {
            shared,
            join: Some(join),
        })
    }

    #[cfg(test)]
    pub(in crate::wasm_sandbox) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.shared.stop();
        if let Some(j) = self.join.take() {
            if j.join().is_err() {
                tracing::error!("the epoch watchdog thread panicked");
            }
        }
    }
}

fn run(engine: wasmtime::Engine, shared: Arc<Shared>) {
    while !shared.stop.load(Ordering::Acquire) {
        {
            let mut hot = shared.hot.lock();
            while *hot == 0 && !shared.stop.load(Ordering::Acquire) {
                shared.wake.wait(&mut hot);
            }
        }
        if shared.stop.load(Ordering::Acquire) {
            break;
        }

        while *shared.hot.lock() > 0 && !shared.stop.load(Ordering::Acquire) {
            // Epochs request a check; the guest's monotonic meter determines
            // exhaustion even when the scheduler delivers this tick late.
            std::thread::sleep(Duration::from_micros(EPOCH_TICK_US));
            engine.increment_epoch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_an_idle_watchdog_releases_its_waiter() {
        let watchdog =
            Watchdog::start(wasmtime::Engine::default()).expect("the watchdog must start");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            drop(watchdog);
            done_tx
                .send(())
                .expect("the shutdown observer must remain available");
        });
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("an idle watchdog must stop without losing its wake notification");
        join.join().expect("watchdog shutdown must not panic");
    }
}
