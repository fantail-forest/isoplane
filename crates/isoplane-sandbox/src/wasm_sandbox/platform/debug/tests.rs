use super::*;
use crate::wasm_sandbox::platform::{NativeRequest, PlatformServices};
use crate::wasm_sandbox::{
    filesystem::GuestFileSystem,
    platform::{GuestImport, PlatformAbstractionLayer},
};

fn debug_platform(
    bindings: Box<dyn PlatformServices>,
    wait: DebugWait,
) -> PlatformAbstractionLayer {
    PlatformAbstractionLayer::debugging(
        Services::Fixture(bindings),
        GuestFileSystem::platform(&Default::default()),
        wait,
    )
}

#[test]
fn debug_bindings_preserve_the_application_memory_ceiling() {
    let bindings = debug_platform(Box::new(Readiness::default()), DebugWait::default());
    assert_eq!(
        bindings.memory_limit_bytes(),
        Some(isoplane_contracts::config::Limits::default().instance_memory_max),
        "debugging must retain the application's memory limit"
    );
}

#[derive(Default)]
struct Readiness {
    calls: usize,
    malformed: bool,
}
impl PlatformServices for Readiness {
    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(isoplane_contracts::config::Limits::default().instance_memory_max)
    }

    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn native_io(&mut self, request: NativeRequest) -> Result<Response, Error> {
        assert!(
            matches!(request, Handle(HandleRequest::Ready(_))),
            "debug waiting must use existing readiness capabilities"
        );
        self.calls += 1;
        if self.malformed {
            return Ok(Response::Handle(
                isoplane_contracts::guest::native_io::ResourceHandle(1),
            ));
        }
        Ok(Response::Ready(self.calls > 1))
    }
    fn call_future(
        &mut self,
        _: GuestImport<'_>,
    ) -> Option<isoplane_contracts::identity::OperationId> {
        panic!("unexpected future")
    }
    fn call_sync(&mut self, _: GuestImport<'_>) -> i64 {
        panic!("unexpected sync")
    }
    fn slice_clock_ms(&self) -> u64 {
        0
    }
}

#[test]
fn local_poll_waits_until_the_host_reports_readiness() {
    let mut bindings = debug_platform(
        Box::new(Readiness {
            calls: 0,
            malformed: false,
        }),
        DebugWait::default(),
    );
    let result = bindings.native_io(Handle(HandleRequest::Poll(vec![
        isoplane_contracts::guest::native_io::ResourceHandle(1),
    ])));
    assert!(
        matches!(result, Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]),
        "local waiting must return the index of a host-ready resource"
    );
}

#[test]
fn stopping_a_debug_session_ends_its_readiness_wait() {
    let mut bindings = debug_platform(
        Box::new(Readiness {
            calls: 0,
            malformed: false,
        }),
        {
            let wait = DebugWait::default();
            wait.interrupt().stop();
            wait
        },
    );
    let result = bindings.native_io(Handle(HandleRequest::Poll(vec![
        isoplane_contracts::guest::native_io::ResourceHandle(1),
    ])));
    assert!(
        matches!(
            result,
            Err(Error::Unsupported("local debugger session stopped"))
        ),
        "a stopped debugger must release its native readiness wait"
    );
}

#[test]
fn an_empty_debug_poll_refuses_instead_of_waiting_forever() {
    let mut bindings = debug_platform(
        Box::new(Readiness {
            calls: 0,
            malformed: false,
        }),
        DebugWait::default(),
    );
    assert!(
        matches!(
            bindings.native_io(Handle(HandleRequest::Poll(vec![]))),
            Err(Error::Unsupported(_))
        ),
        "a local debugger needs at least one wake source"
    );
}

#[test]
fn malformed_host_readiness_is_refused_instead_of_treated_as_ready() {
    let mut bindings = debug_platform(
        Box::new(Readiness {
            calls: 0,
            malformed: true,
        }),
        DebugWait::default(),
    );
    assert!(
        matches!(
            bindings.native_io(Handle(HandleRequest::Poll(vec![
                isoplane_contracts::guest::native_io::ResourceHandle(1)
            ]))),
            Err(Error::Unsupported(_))
        ),
        "a malformed readiness reply must fail the local debugger wait"
    );
}
