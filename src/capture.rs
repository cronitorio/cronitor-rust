//! Error and message capture.
//!
//! Events are bound to a monitor and a run with the reserved tags
//! `cronitor.monitor` and `cronitor.series`. Inside [`Client::job`] both are
//! filled in for captures made on the job's thread.

use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::collections::hash_map::RandomState;
use std::error::Error as StdError;
use std::fmt::{self, Debug, Display, Write};
use std::hash::{BuildHasher, Hasher};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::ingest::{format_timestamp, sdk_info};
use crate::stack;
use crate::util::{display_text, truncate};
use crate::{Client, Monitor};

const MONITOR_TAG: &str = "cronitor.monitor";
const SERIES_TAG: &str = "cronitor.series";

const MAX_VALUE_LENGTH: usize = 4000;
const MAX_MESSAGE_LENGTH: usize = 4000;
const MAX_TAGS: usize = 50;
const MAX_TAG_KEY_LENGTH: usize = 64;
const MAX_TAG_VALUE_LENGTH: usize = 400;
const MAX_FINGERPRINT_PARTS: usize = 32;
const MAX_FINGERPRINT_PART_LENGTH: usize = 1024;
const MAX_FIELD_LENGTH: usize = 255;
const MAX_TYPE_LENGTH: usize = 128;
const MAX_MECHANISM_LENGTH: usize = 64;
const MAX_CHAINED_ERRORS: usize = 10;
/// Containers nested deeper than this inside one `extra` value are replaced by a note.
const MAX_EXTRA_DEPTH: usize = 10;

/// Severity of a captured event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// The application cannot continue.
    Fatal,
    /// An error; the default for [`Client::capture_error`].
    Error,
    /// Something unexpected that is not an error.
    Warning,
    /// Informational; the default for [`Client::capture_message`].
    Info,
    /// Debugging detail.
    Debug,
}

impl Level {
    /// The value sent as the event's `level`.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Fatal => "fatal",
            Level::Error => "error",
            Level::Warning => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }
}

impl Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional parameters for [`Client::capture_error`] and
/// [`Client::capture_message`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureOptions {
    monitor: Option<String>,
    series: Option<String>,
    level: Option<Level>,
    tags: Vec<(String, String)>,
    extra: Vec<(String, Value)>,
    fingerprint: Option<Vec<String>>,
}

impl CaptureOptions {
    /// Options with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the event to the monitor with this key.
    pub fn monitor(mut self, key: impl Into<String>) -> Self {
        self.monitor = Some(key.into());
        self
    }

    /// Bind the event to one run of the monitor: the `series` of its pings.
    pub fn series(mut self, series: impl Display) -> Self {
        self.series = Some(display_text(&series));
        self
    }

    /// Set the level. The default is `Error` for errors and `Info` for messages.
    pub fn level(mut self, level: Level) -> Self {
        self.level = Some(level);
        self
    }

    /// Add a tag. At most 50 tags are sent, with keys up to 64 and values up
    /// to 400 characters.
    pub fn tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        if self.tags.len() < 2 * MAX_TAGS {
            let (key, value) = (key.into(), value.into());
            self.tags.push((
                truncate(&key, MAX_TAG_KEY_LENGTH).to_string(),
                truncate(&value, MAX_TAG_VALUE_LENGTH).to_string(),
            ));
        }
        self
    }

    /// Add a value to the event's `extra` data, for example a number, a
    /// string or `serde_json::json!({...})`.
    pub fn extra(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.extra.push((key.into(), value.into()));
        self
    }

    /// Group the event by these parts instead of Cronitor's default grouping.
    /// Pass a one-element array for a single string. At most 32 parts of up
    /// to 1024 characters are sent.
    pub fn fingerprint<I, S>(mut self, parts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let parts = parts
            .into_iter()
            .take(MAX_FINGERPRINT_PARTS)
            .map(|part| truncate(&part.into(), MAX_FINGERPRINT_PART_LENGTH).to_string())
            .collect();
        self.fingerprint = Some(parts);
        self
    }
}

/// The run that captures on this thread are bound to.
struct JobFrame {
    monitor: String,
    series: String,
    env: Option<String>,
}

thread_local! {
    static JOBS: RefCell<Vec<JobFrame>> = const { RefCell::new(Vec::new()) };
}

/// The monitor, series and environment an event is sent with: explicit values
/// first, then the job running on this thread.
fn binding(
    mut monitor: Option<String>,
    mut series: Option<String>,
    mut env: Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    let _ = JOBS.try_with(|jobs| {
        let Ok(jobs) = jobs.try_borrow() else {
            return;
        };
        let Some(job) = jobs.last() else {
            return;
        };
        if monitor.as_deref().map_or(true, |m| m == job.monitor) {
            monitor = Some(job.monitor.clone());
            series.get_or_insert_with(|| job.series.clone());
            if env.is_none() {
                env = job.env.clone();
            }
        }
    });
    (monitor, series, env)
}

/// How an error reached the SDK.
#[derive(Clone, Copy)]
pub(crate) struct Mechanism {
    kind: &'static str,
    handled: bool,
}

impl Mechanism {
    /// An error the application passed to a capture method.
    const MANUAL: Self = Self {
        kind: "generic",
        handled: true,
    };
}

impl Client {
    /// Send an error event with its chain of [`source`](StdError::source)
    /// errors (at most 10, oldest cause first) and the stack of this call.
    /// Returns the event id, or `None` when the event was not queued, for
    /// example when no ingest key is configured.
    ///
    /// Rust errors carry no stack trace, so the frames are those of the code
    /// that called this method. A `dyn Error` is named after the first word
    /// of its `Debug` form. Pass a boxed or `anyhow` error as
    /// `client.capture_error(&*error, ...)` or `error.as_ref()`.
    ///
    /// The event is sent from a background thread; this call never blocks on
    /// the network and never panics.
    pub fn capture_error<E>(&self, error: &E, options: CaptureOptions) -> Option<String>
    where
        E: StdError + ?Sized,
    {
        guarded(|| self.send_error(error, options, None))
    }

    fn send_error<E>(
        &self,
        error: &E,
        options: CaptureOptions,
        bound: Option<(&str, Option<&str>)>,
    ) -> Option<String>
    where
        E: StdError + ?Sized,
    {
        if !self.transport.ready() {
            return None;
        }
        let frames = stack::frames(&Backtrace::force_capture(), false);
        let (module, name) = type_of(error);
        let mut values = vec![exception_value(
            &name,
            module,
            &display_text(error),
            Mechanism::MANUAL,
            frames,
        )];
        let mut cause = error.source();
        while let Some(error) = cause.filter(|_| values.len() < MAX_CHAINED_ERRORS) {
            values.push(exception_value(
                &debug_type_name(error),
                None,
                &display_text(error),
                Mechanism::MANUAL,
                Vec::new(),
            ));
            cause = error.source();
        }
        values.reverse();
        let (event_id, mut event) = self.base_event(options, Level::Error, bound);
        event.insert("exception".into(), json!({"values": values}));
        self.submit(event_id, event)
    }

    /// Send a message event. Returns the event id, or `None` when the event
    /// was not queued, for example when no ingest key is configured.
    ///
    /// The event is sent from a background thread; this call never blocks on
    /// the network and never panics.
    pub fn capture_message(
        &self,
        message: impl AsRef<str>,
        options: CaptureOptions,
    ) -> Option<String> {
        guarded(|| self.send_message(message.as_ref(), options, None))
    }

    /// Wait up to `timeout` for queued events to be sent. Returns `true`
    /// when the queue was emptied in time.
    ///
    /// Events are sent by a background thread that ends with the process, so
    /// call this before the process exits, for example at the end of `main`
    /// or of a serverless handler.
    pub fn flush(&self, timeout: Duration) -> bool {
        self.transport.flush(timeout)
    }

    fn send_message(
        &self,
        message: &str,
        options: CaptureOptions,
        bound: Option<(&str, Option<&str>)>,
    ) -> Option<String> {
        if !self.transport.ready() {
            return None;
        }
        let (event_id, mut event) = self.base_event(options, Level::Info, bound);
        event.insert(
            "message".into(),
            json!({"formatted": truncate(message, MAX_MESSAGE_LENGTH)}),
        );
        self.submit(event_id, event)
    }

    fn submit(&self, event_id: String, event: Map<String, Value>) -> Option<String> {
        self.transport
            .submit_event(&event_id, Value::Object(event))
            .then_some(event_id)
    }

    /// The fields every event has. `bound` is the key and environment of the
    /// [`Monitor`] the capture was made through.
    fn base_event(
        &self,
        options: CaptureOptions,
        default_level: Level,
        bound: Option<(&str, Option<&str>)>,
    ) -> (String, Map<String, Value>) {
        let tag = |name: &str| {
            options
                .tags
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let monitor = bound
            .map(|(key, _)| key.to_string())
            .or(options.monitor)
            .or_else(|| tag(MONITOR_TAG));
        let series = options.series.or_else(|| tag(SERIES_TAG));
        let env = bound.and_then(|(_, env)| env).map(str::to_string);
        let (monitor, series, env) = binding(monitor, series, env);
        let env = env.or_else(|| self.config.environment().map(str::to_string));

        let mut tags = Map::new();
        let bindings = [(MONITOR_TAG, monitor), (SERIES_TAG, series)]
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_string(), value?)));
        for (key, value) in bindings.chain(options.tags) {
            let key = truncate(&key, MAX_TAG_KEY_LENGTH);
            if tags.len() < MAX_TAGS && !tags.contains_key(key) {
                let value = truncate(&value, MAX_TAG_VALUE_LENGTH).to_string();
                tags.insert(key.to_string(), Value::String(value));
            }
        }
        let extra: Map<String, Value> = options
            .extra
            .into_iter()
            .map(|(key, value)| (key, json_safe(value, 1)))
            .collect();

        let event_id = new_event_id();
        let mut event = Map::new();
        event.insert("event_id".into(), json!(event_id));
        event.insert(
            "timestamp".into(),
            json!(format_timestamp(SystemTime::now())),
        );
        event.insert("platform".into(), json!("native"));
        event.insert(
            "level".into(),
            json!(options.level.unwrap_or(default_level).as_str()),
        );
        event.insert(
            "server_name".into(),
            json!(truncate(&server_name(), MAX_FIELD_LENGTH)),
        );
        event.insert("tags".into(), Value::Object(tags));
        event.insert("extra".into(), Value::Object(extra));
        event.insert("sdk".into(), sdk_info());
        if let Some(fingerprint) = options.fingerprint {
            event.insert("fingerprint".into(), json!(fingerprint));
        }
        if let Some(release) = self.config.release() {
            event.insert("release".into(), json!(truncate(release, MAX_FIELD_LENGTH)));
        }
        if let Some(env) = env {
            event.insert(
                "environment".into(),
                json!(truncate(&env, MAX_FIELD_LENGTH)),
            );
        }
        (event_id, event)
    }
}

impl Monitor {
    /// [`Client::capture_error`] bound to this monitor and its environment.
    pub fn capture_error<E>(&self, error: &E, options: CaptureOptions) -> Option<String>
    where
        E: StdError + ?Sized,
    {
        guarded(|| {
            let bound = Some((self.key(), self.env()));
            self.client().send_error(error, options, bound)
        })
    }

    /// [`Client::capture_message`] bound to this monitor and its environment.
    pub fn capture_message(
        &self,
        message: impl AsRef<str>,
        options: CaptureOptions,
    ) -> Option<String> {
        guarded(|| {
            let bound = Some((self.key(), self.env()));
            self.client().send_message(message.as_ref(), options, bound)
        })
    }
}

/// Run a capture so that a panic inside it never reaches the application.
fn guarded(capture: impl FnOnce() -> Option<String>) -> Option<String> {
    panic::catch_unwind(AssertUnwindSafe(capture)).unwrap_or_else(|_| {
        log::warn!("Cronitor could not capture an event: the capture panicked.");
        None
    })
}

/// One entry of `exception.values`. `frames` are oldest call first.
fn exception_value(
    name: &str,
    module: Option<&str>,
    value: &str,
    mechanism: Mechanism,
    frames: Vec<Value>,
) -> Value {
    let mut out = Map::new();
    out.insert("type".into(), json!(truncate(name, MAX_TYPE_LENGTH)));
    out.insert("value".into(), json!(truncate(value, MAX_VALUE_LENGTH)));
    if let Some(module) = module {
        out.insert("module".into(), json!(truncate(module, MAX_FIELD_LENGTH)));
    }
    out.insert(
        "mechanism".into(),
        json!({
            "type": truncate(mechanism.kind, MAX_MECHANISM_LENGTH),
            "handled": mechanism.handled,
        }),
    );
    if !frames.is_empty() {
        out.insert("stacktrace".into(), json!({"frames": frames}));
    }
    Value::Object(out)
}

/// The module path and name of an error's type.
fn type_of<E: StdError + ?Sized>(error: &E) -> (Option<&'static str>, String) {
    let mut full = std::any::type_name::<E>().trim_start_matches('&');
    while let Some(boxed) = full
        .strip_prefix("alloc::boxed::Box<")
        .and_then(|inner| inner.strip_suffix('>'))
    {
        full = boxed;
    }
    if full.starts_with("dyn ") {
        return (None, debug_type_name(error));
    }
    let (module, name) = split_type_name(full);
    (module, name.to_string())
}

/// Split `std::io::error::Error` into `std::io::error` and `Error`. Generic
/// arguments stay with the name.
pub(crate) fn split_type_name(full: &str) -> (Option<&str>, &str) {
    let full = full.trim_start_matches('&');
    let path_end = full.find('<').unwrap_or(full.len());
    match full[..path_end].rfind("::") {
        Some(at) => (Some(&full[..at]), &full[at + 2..]),
        None => (None, full),
    }
}

/// The first word of an error's `Debug` form, which for a derived `Debug` is
/// the name of the type or of the enum variant. `Error` when there is none.
fn debug_type_name<E: Debug + ?Sized>(error: &E) -> String {
    /// Keeps the start of the output and stops the formatting after it.
    struct Start(String);

    impl Write for Start {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0.push_str(truncate(text, 2 * MAX_TYPE_LENGTH));
            if self.0.len() > 2 * MAX_TYPE_LENGTH {
                return Err(fmt::Error);
            }
            Ok(())
        }
    }

    let mut start = Start(String::new());
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = write!(start, "{error:?}");
    }));
    let end = start
        .0
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(start.0.len());
    match &start.0[..end] {
        "" => "Error".to_string(),
        name => name.to_string(),
    }
}

fn json_safe(value: Value, depth: usize) -> Value {
    match value {
        Value::Array(_) | Value::Object(_) if depth >= MAX_EXTRA_DEPTH => {
            json!("<nested too deeply>")
        }
        Value::Array(items) => items
            .into_iter()
            .map(|item| json_safe(item, depth + 1))
            .collect(),
        Value::Object(map) => map
            .into_iter()
            .map(|(key, item)| (key, json_safe(item, depth + 1)))
            .collect::<Map<String, Value>>()
            .into(),
        scalar => scalar,
    }
}

fn server_name() -> String {
    hostname::get()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 32 hexadecimal characters that differ for every event.
fn new_event_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let half = |salt: u8| {
        // each RandomState has its own keys, seeded from the operating system
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(nanos);
        hasher.write_u64(count);
        hasher.write_u8(salt);
        hasher.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names_are_split_into_module_and_name() {
        assert_eq!(
            split_type_name("std::io::error::Error"),
            (Some("std::io::error"), "Error")
        );
        assert_eq!(
            split_type_name("myapp::Failed<alloc::string::String>"),
            (Some("myapp"), "Failed<alloc::string::String>")
        );
        assert_eq!(split_type_name("&str"), (None, "str"));
        let boxed: Box<std::num::ParseIntError> = Box::new("x".parse::<u8>().unwrap_err());
        assert_eq!(
            type_of(&boxed),
            (Some("core::num::error"), "ParseIntError".to_string())
        );
    }

    #[test]
    fn event_ids_are_32_hex_characters_and_differ() {
        let ids: std::collections::HashSet<String> = (0..1000).map(|_| new_event_id()).collect();
        assert_eq!(ids.len(), 1000);
        assert!(ids
            .iter()
            .all(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())));
    }
}
