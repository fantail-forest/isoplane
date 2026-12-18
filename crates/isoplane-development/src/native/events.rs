//! Only the native callback adapter sees the borrowed event records.
use super::values::NativeText;
use crate::session::SessionEvent;
use std::ffi::c_void;

/// Which event a `NativeEvent` is, and so which member of its details it carries.
#[repr(C)]
pub enum NativeEventKind {
    Ready,
    Reloaded,
    DebuggerDetached,
    DebuggerDetachPrepared,
    DebuggerDetachFailed,
    ReloadFailed,
    ApplicationLog,
    Diagnostic,
}

/// An event of a local session, lent to the managed owner for the callback.
#[repr(C)]
pub struct NativeEvent {
    pub kind: NativeEventKind,
    pub details: NativeEventDetails,
}

/// What an event says, by its kind. `DebuggerDetachPrepared` says nothing.
#[repr(C)]
pub union NativeEventDetails {
    /// For `Ready`, `Reloaded` and `DebuggerDetached`.
    pub serving: NativeServing,
    /// For `DebuggerDetachFailed` and `ReloadFailed`, why; for `Diagnostic`, the record.
    pub text: NativeText,
    /// For `ApplicationLog`.
    pub application_log: NativeApplicationLog,
}

/// The application and the address it serves at.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeServing {
    pub app: NativeText,
    pub url: NativeText,
}

/// A line the application logged.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeApplicationLog {
    /// The severity the application gave it, from 0 for trace to 4 for error.
    pub level: u64,
    /// The text the application logged.
    pub fields: NativeText,
}

impl NativeEvent {
    /// The lent strings stay with the session event until the callback returns.
    fn borrowed(event: &SessionEvent) -> Self {
        let serving = |app: &str, url: &str| NativeEventDetails {
            serving: NativeServing {
                app: NativeText::borrowed(app),
                url: NativeText::borrowed(url),
            },
        };
        let text = |text: &str| NativeEventDetails {
            text: NativeText::borrowed(text),
        };
        let (kind, details) = match event {
            SessionEvent::Ready { app, url } => (NativeEventKind::Ready, serving(app, url)),
            SessionEvent::Reloaded { app, url } => (NativeEventKind::Reloaded, serving(app, url)),
            SessionEvent::DebuggerDetached { app, url } => {
                (NativeEventKind::DebuggerDetached, serving(app, url))
            }
            SessionEvent::DebuggerDetachPrepared => {
                (NativeEventKind::DebuggerDetachPrepared, text(""))
            }
            SessionEvent::DebuggerDetachFailed { detail } => {
                (NativeEventKind::DebuggerDetachFailed, text(detail))
            }
            SessionEvent::ReloadFailed { detail } => (NativeEventKind::ReloadFailed, text(detail)),
            SessionEvent::ApplicationLog { level, fields } => (
                NativeEventKind::ApplicationLog,
                NativeEventDetails {
                    application_log: NativeApplicationLog {
                        level: *level,
                        fields: NativeText::borrowed(fields),
                    },
                },
            ),
            SessionEvent::Diagnostic { text: record } => {
                (NativeEventKind::Diagnostic, text(record))
            }
        };
        NativeEvent { kind, details }
    }
}

/// Native callers lend the callback and its context until run returns.
/// Each native record borrows the owned event for exactly one callback.
pub(super) fn native_events(
    callback: extern "C" fn(*mut c_void, *const NativeEvent),
    context: *mut c_void,
) -> impl Fn(SessionEvent) + Send + Sync + 'static {
    let context = context as usize;
    move |event| callback(context as *mut c_void, &NativeEvent::borrowed(&event))
}

#[cfg(test)]
mod tests;
