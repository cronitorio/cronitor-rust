//! The `before_send` hook of [`crate::Config::with_before_send`].

use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;

use serde_json::{Map, Value};

/// What kind of capture an event comes from, for [`EventHint::kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EventKind {
    /// [`crate::Client::capture_error`] and `capture_anyhow`.
    Error,
    /// [`crate::Client::capture_message`], and events made from log records.
    Message,
    /// A panic, sent by the panic hook (also a panic inside a job).
    Panic,
    /// An error returned by a job of [`crate::Client::job`], or a job panic
    /// when the panic hook is off.
    JobFailure,
}

/// What the `before_send` hook gets besides the event.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventHint {
    kind: EventKind,
}

impl EventHint {
    pub(crate) fn new(kind: EventKind) -> Self {
        Self { kind }
    }

    /// The kind of capture the event comes from.
    pub fn kind(&self) -> EventKind {
        self.kind
    }
}

type Hook = dyn Fn(Map<String, Value>, &EventHint) -> Option<Map<String, Value>> + Send + Sync;

/// A `before_send` hook. Two are equal when they are the same hook.
#[derive(Clone)]
pub(crate) struct BeforeSend(Arc<Hook>);

impl BeforeSend {
    pub(crate) fn new<F>(hook: F) -> Self
    where
        F: Fn(Map<String, Value>, &EventHint) -> Option<Map<String, Value>> + Send + Sync + 'static,
    {
        Self(Arc::new(hook))
    }

    /// The event the hook returns: `Ok(None)` when it dropped the event,
    /// `Err(())` when it panicked. The event keeps its `event_id`.
    pub(crate) fn apply(&self, event: Value, hint: &EventHint) -> Result<Option<Value>, ()> {
        let Value::Object(event) = event else {
            return Ok(Some(event));
        };
        let event_id = event.get("event_id").cloned();
        let out =
            panic::catch_unwind(AssertUnwindSafe(|| (self.0)(event, hint))).map_err(|_| ())?;
        Ok(out.map(|mut event| {
            if let Some(event_id) = event_id {
                event.insert("event_id".into(), event_id);
            }
            Value::Object(event)
        }))
    }
}

impl fmt::Debug for BeforeSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BeforeSend(..)")
    }
}

impl PartialEq for BeforeSend {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for BeforeSend {}
