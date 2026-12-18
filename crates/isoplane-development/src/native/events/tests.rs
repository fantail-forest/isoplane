use super::*;
use crate::session::EventOutput;
use parking_lot::Mutex;

extern "C" fn record(context: *mut c_void, event: *const NativeEvent) {
    // SAFETY: each test keeps its log alive until every event source is dropped,
    // and the event is lent for this call.
    let (log, event) = unsafe { (&*context.cast::<Mutex<Vec<String>>>(), &*event) };
    // SAFETY: each arm reads the member its kind selects, which borrows live text.
    let entry = unsafe {
        match event.kind {
            NativeEventKind::ApplicationLog => format!(
                "application log {}: {}",
                event.details.application_log.level,
                event.details.application_log.fields.read().expect("UTF-8")
            ),
            NativeEventKind::Diagnostic => {
                format!("diagnostic: {}", event.details.text.read().expect("UTF-8"))
            }
            _ => "other".to_string(),
        }
    };
    log.lock().push(entry);
}

fn events(log: &Mutex<Vec<String>>) -> EventOutput {
    EventOutput::new(native_events(
        record,
        (log as *const Mutex<Vec<String>>).cast_mut().cast(),
    ))
}

#[test]
fn a_guest_log_line_is_an_application_log_and_another_record_is_one_diagnostic_line() {
    let log = Mutex::new(Vec::new());
    let events = events(&log);
    let events = events.emitter();
    let subscriber = events.subscriber("info").expect("a filter");
    tracing::dispatcher::with_default(&subscriber, || {
        tracing::info!(target: isoplane_sandbox::wasm_sandbox::GUEST_LOG_TARGET, level = 3u8, fields = %"{\"message\":\"hi\"}", "guest log");
        tracing::info!(target: "isoplane_execution::execution_engine", instance = 7, "activated");
    });
    assert_eq!(
        *log.lock(),
        [
            "application log 3: {\"message\":\"hi\"}",
            "diagnostic: INFO isoplane_execution::execution_engine: activated instance=7",
        ],
        "the application's line keeps its severity and text, and a host record is formatted once"
    );
}

#[test]
fn retained_event_sources_cannot_call_a_released_managed_context() {
    let log = Mutex::new(Vec::new());
    let lifetime = events(&log);
    let events = lifetime.emitter().clone();
    events.emit(SessionEvent::DebuggerDetachPrepared);
    assert_eq!(log.lock().len(), 1, "a live session must deliver its event");
    drop(lifetime);
    events.emit(SessionEvent::DebuggerDetachPrepared);
    assert_eq!(
        log.lock().len(),
        1,
        "retained subscribers must not enter a released managed context"
    );
}
