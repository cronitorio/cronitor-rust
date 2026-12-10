//! Error and message capture.
//!
//! Events are bound to a monitor and a run with the reserved tags
//! `cronitor.monitor` and `cronitor.series`. Inside [`Client::job`] both are
//! filled in for captures made on the job's thread.

use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::error::Error as StdError;
use std::fmt::{self, Debug, Display, Write};
use std::hash::{BuildHasher, Hash, Hasher};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::ingest::{format_timestamp, sdk_info};
use crate::scope::{Breadcrumb, Scope, User};
use crate::stack;
use crate::util::{display_text, in_sdk_formatting, truncate, with_in_sdk, with_sdk_formatting};
use crate::{Client, Monitor};

const MONITOR_TAG: &str = "cronitor.monitor";
const SERIES_TAG: &str = "cronitor.series";

const MAX_VALUE_LENGTH: usize = 4000;
pub(crate) const MAX_MESSAGE_LENGTH: usize = 4000;
const MAX_TAGS: usize = 50;
const MAX_TAG_KEY_LENGTH: usize = 64;
const MAX_TAG_VALUE_LENGTH: usize = 400;
const MAX_FINGERPRINT_PARTS: usize = 32;
const MAX_FINGERPRINT_PART_LENGTH: usize = 1024;
pub(crate) const MAX_FIELD_LENGTH: usize = 255;
const MAX_TYPE_LENGTH: usize = 128;
const MAX_MECHANISM_LENGTH: usize = 64;
pub(crate) const MAX_CHAINED_ERRORS: usize = 10;
/// How many captured errors one job run remembers, to not send them twice.
const MAX_REMEMBERED_CAPTURES: usize = 1000;
/// How long a failed job waits for its event to be sent.
const JOB_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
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

/// A job running on this thread: what its captures are bound to, and the
/// errors captured during the run.
struct JobFrame {
    monitor: String,
    series: String,
    env: Option<String>,
    capture_panics: bool,
    captured: Vec<u64>,
}

enum PanicClient {
    Unset,
    Default(Client),
    Explicit(Client),
}

impl PanicClient {
    fn client(&self) -> Option<&Client> {
        match self {
            PanicClient::Unset => None,
            PanicClient::Default(client) | PanicClient::Explicit(client) => Some(client),
        }
    }
}

static PANIC_CLIENT: OnceLock<Mutex<PanicClient>> = OnceLock::new();
static ACTIVE_HOOK: OnceLock<Mutex<Option<Weak<()>>>> = OnceLock::new();

fn panic_client() -> &'static Mutex<PanicClient> {
    PANIC_CLIENT.get_or_init(|| Mutex::new(PanicClient::Unset))
}

fn active_hook() -> &'static Mutex<Option<Weak<()>>> {
    ACTIVE_HOOK.get_or_init(|| Mutex::new(None))
}

thread_local! {
    static JOBS: RefCell<Vec<JobFrame>> = const { RefCell::new(Vec::new()) };
    /// The stack of the latest panic on this thread, recorded by the panic hook.
    static PANIC_STACK: RefCell<Option<Backtrace>> = const { RefCell::new(None) };
    /// True while our panic hook is executing `on_panic`; suppresses SDK logging.
    static IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
    /// True while an outer copy of our panic hook is handling the current panic.
    static PANIC_HANDLED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn in_panic_hook() -> bool {
    IN_PANIC_HOOK.try_with(Cell::get).unwrap_or(false)
}

/// Marks a job as running on this thread until it is dropped.
pub(crate) struct JobGuard {
    entered: bool,
}

/// Bind captures on this thread to a run of `monitor`. With `capture_panics`
/// the stack of a panic in the job is recorded for [`Client::capture_job_failure`].
pub(crate) fn enter_job(
    monitor: &str,
    series: &str,
    env: Option<&str>,
    capture_panics: bool,
) -> JobGuard {
    if capture_panics {
        ensure_panic_hook();
    }
    take_panic_stack();
    let frame = JobFrame {
        monitor: monitor.to_string(),
        series: series.to_string(),
        env: env.map(str::to_string),
        capture_panics,
        captured: Vec::new(),
    };
    let entered = JOBS
        .try_with(|jobs| {
            jobs.try_borrow_mut()
                .map(|mut jobs| jobs.push(frame))
                .is_ok()
        })
        .unwrap_or(false);
    JobGuard { entered }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if self.entered {
            let _ = JOBS.try_with(|jobs| jobs.try_borrow_mut().map(|mut jobs| jobs.pop()));
        }
    }
}

/// Register `client` as the default panic hook client and ensure the hook is
/// installed, unless the current thread is panicking. An explicit
/// [`Client::install_panic_hook`] call always wins and keeps winning.
pub(crate) fn install_default_panic_hook(client: &Client) {
    if thread::panicking() {
        return;
    }
    let _previous = {
        let mut slot = panic_client().lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, PanicClient::Explicit(_)) {
            None
        } else {
            Some(std::mem::replace(
                &mut *slot,
                PanicClient::Default(client.clone()),
            ))
        }
    };
    ensure_panic_hook();
}

/// Chain our panic hook before the previously installed hook when no
/// installed copy of our hook is still alive.
fn ensure_panic_hook() {
    if thread::panicking() {
        return;
    }
    let mut slot = active_hook().lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().and_then(Weak::upgrade).is_some() {
        return;
    }
    let token = Arc::new(());
    *slot = Some(Arc::downgrade(&token));
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _keep_alive = &token;
        let already_handled = PANIC_HANDLED
            .try_with(|flag| flag.replace(true))
            .unwrap_or(true);
        struct ResetHandled(bool);
        impl Drop for ResetHandled {
            fn drop(&mut self) {
                if !self.0 {
                    let _ = PANIC_HANDLED.try_with(|flag| flag.set(false));
                }
            }
        }
        let _reset_handled = ResetHandled(already_handled);
        if !already_handled {
            struct ResetInHook;
            impl Drop for ResetInHook {
                fn drop(&mut self) {
                    let _ = IN_PANIC_HOOK.try_with(|flag| flag.set(false));
                }
            }
            let _ = IN_PANIC_HOOK.try_with(|flag| flag.set(true));
            let _reset_in_hook = ResetInHook;
            // Panicking inside a panic hook aborts the process even under
            // catch_unwind, so `on_panic` must not invoke user code or `log::*`.
            on_panic(info.payload());
        }
        previous(info);
    }));
}

pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send), in_job: bool) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if in_job {
        "job panicked".to_string()
    } else {
        "Box<dyn Any>".to_string()
    }
}

fn on_panic(payload: &(dyn std::any::Any + Send)) {
    with_in_sdk(|| on_panic_inner(payload));
}

fn on_panic_inner(payload: &(dyn std::any::Any + Send)) {
    if in_sdk_formatting() {
        return;
    }
    let client = panic_client()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .client()
        .cloned()
        .filter(|client| client.transport.is_ready());
    let (in_job, job_wants_stack) = JOBS
        .try_with(|jobs| {
            jobs.try_borrow()
                .ok()
                .map(|jobs| (!jobs.is_empty(), jobs.iter().any(|job| job.capture_panics)))
                .unwrap_or((false, false))
        })
        .unwrap_or((false, false));
    if client.is_none() && !job_wants_stack {
        return;
    }
    let backtrace = Backtrace::force_capture();
    let mut sent = false;
    if let Some(client) = client {
        let message = panic_payload_message(payload, in_job);
        let frames = stack::frames(&backtrace, true);
        let values = [exception_value(
            "panic",
            None,
            &message,
            Mechanism::PANIC,
            frames,
        )];
        let (event_id, mut event) =
            client.base_event(CaptureOptions::new(), Level::Fatal, None, false);
        event.insert("exception".into(), json!({"values": values}));
        if client.submit(event_id, event).is_some() {
            remember_captured(&message);
            sent = true;
            client.transport.flush(JOB_FLUSH_TIMEOUT);
        }
    }
    if !sent && job_wants_stack {
        let _ = PANIC_STACK.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                *slot = Some(backtrace);
            }
        });
    }
}

fn take_panic_stack() -> Option<Backtrace> {
    PANIC_STACK
        .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
        .ok()
        .flatten()
}

fn text_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Note in every job running on this thread that an error with this text was sent.
fn remember_captured(text: &str) {
    let hash = text_hash(text);
    let _ = JOBS.try_with(|jobs| {
        if let Ok(mut jobs) = jobs.try_borrow_mut() {
            for job in jobs.iter_mut() {
                if job.captured.len() < MAX_REMEMBERED_CAPTURES {
                    job.captured.push(hash);
                }
            }
        }
    });
}

/// True when an error with this text was sent during the innermost job on this thread.
fn captured_in_job(text: &str) -> bool {
    let hash = text_hash(text);
    JOBS.try_with(|jobs| {
        jobs.try_borrow()
            .ok()
            .and_then(|jobs| jobs.last().map(|job| job.captured.contains(&hash)))
            .unwrap_or(false)
    })
    .unwrap_or(false)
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
    /// An error or panic that failed a job.
    const JOB: Self = Self {
        kind: "cronitor.job",
        handled: false,
    };
    /// A panic captured by the global panic hook.
    const PANIC: Self = Self {
        kind: "panic",
        handled: false,
    };
    #[cfg(feature = "tracing")]
    pub(crate) const TRACING: Self = Self {
        kind: "tracing",
        handled: true,
    };
    #[cfg(feature = "actix")]
    pub(crate) const ACTIX: Self = Self {
        kind: "actix",
        handled: false,
    };
}

/// What made a job fail.
pub(crate) enum Failure {
    /// The job returned an error of the type with this `std::any::type_name`.
    Error(&'static str),
    /// The job panicked.
    Panic,
}

impl Client {
    /// Explicitly install the process-wide panic hook for this client.
    ///
    /// [`Client::new`] installs the panic hook automatically by default (see
    /// [`crate::Config::with_panic_hook`]). Call this method to choose which
    /// client receives panics when multiple clients exist, or to re-arm the
    /// hook after another library replaced it.
    ///
    /// An explicit `install_panic_hook` call always wins over clients created
    /// with [`Client::new`] and keeps winning across subsequent `Client::new`
    /// calls until another explicit `install_panic_hook` call replaces it.
    /// The hook is chained before the previously installed hook, so the
    /// previous hook still runs for every panic, and never adds another hook
    /// layer while an installed copy is still alive. Does nothing if called
    /// while the current thread is panicking.
    pub fn install_panic_hook(&self) {
        if thread::panicking() {
            return;
        }
        let _previous = {
            let mut slot = panic_client().lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, PanicClient::Explicit(self.clone()))
        };
        ensure_panic_hook();
    }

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
        let text = display_text(error);
        let mut values = vec![exception_value(
            &name,
            module,
            &text,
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
        let (event_id, mut event) = self.base_event(options, Level::Error, bound, true);
        event.insert("exception".into(), json!({"values": values}));
        let event_id = self.submit(event_id, event)?;
        remember_captured(&text);
        Some(event_id)
    }

    /// Send the error or panic that failed the job running on this thread as
    /// an unhandled event, then wait a bounded time for it to be sent.
    ///
    /// Sends nothing when no ingest key is set, or when an error with the
    /// same text was sent during this run of the job. `text` is the `Display`
    /// text of the error or the panic message.
    pub(crate) fn capture_job_failure(
        &self,
        failure: Failure,
        text: &str,
        monitor: &str,
        series: &str,
        env: Option<&str>,
    ) {
        let event_id = guarded(|| {
            if !self.transport.configured() || captured_in_job(text) || !self.transport.ready() {
                return None;
            }
            let (module, name, frames, default_level) = match failure {
                Failure::Error(type_name) => {
                    let (module, name) = match unboxed(type_name) {
                        dynamic if dynamic.starts_with("dyn ") => (None, "Error"),
                        concrete => split_type_name(concrete),
                    };
                    let stack = Backtrace::force_capture();
                    (module, name, stack::frames(&stack, false), Level::Error)
                }
                Failure::Panic => {
                    let frames = match take_panic_stack() {
                        Some(stack) => stack::frames(&stack, true),
                        None => stack::frames(&Backtrace::force_capture(), false),
                    };
                    (None, "panic", frames, Level::Fatal)
                }
            };
            let values = [exception_value(name, module, text, Mechanism::JOB, frames)];
            let options = CaptureOptions::new().series(series);
            let (event_id, mut event) =
                self.base_event(options, default_level, Some((monitor, env)), false);
            event.insert("exception".into(), json!({"values": values}));
            let event_id = self.submit(event_id, event)?;
            remember_captured(text);
            Some(event_id)
        });
        if event_id.is_some() {
            self.transport.flush(JOB_FLUSH_TIMEOUT);
        }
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
        let (event_id, mut event) = self.base_event(options, Level::Info, bound, true);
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

    #[cfg(any(feature = "tracing", feature = "log", feature = "actix"))]
    pub(crate) fn capture_integration_event(
        &self,
        level: Level,
        logger: Option<&str>,
        message: Option<&str>,
        extra: Map<String, Value>,
        exceptions: Option<Vec<Value>>,
    ) -> Option<String> {
        guarded(|| {
            if !self.transport.ready() {
                return None;
            }
            let mut options = CaptureOptions::new().level(level);
            for (key, value) in extra {
                options = options.extra(key, value);
            }
            let unhandled = exceptions
                .iter()
                .flatten()
                .any(|value| value.pointer("/mechanism/handled") == Some(&Value::Bool(false)));
            let (event_id, mut event) = self.base_event(options, level, None, !unhandled);
            if let Some(logger) = logger {
                event.insert("logger".into(), json!(truncate(logger, MAX_FIELD_LENGTH)));
            }
            if let Some(message) = message {
                event.insert(
                    "message".into(),
                    json!({"formatted": truncate(message, MAX_MESSAGE_LENGTH)}),
                );
            }
            if let Some(values) = exceptions.filter(|v| !v.is_empty()) {
                event.insert("exception".into(), json!({"values": values}));
            }
            self.submit(event_id, event)
        })
    }

    /// The fields every event has. `bound` is the key and environment of the
    /// [`Monitor`] the capture was made through.
    fn base_event(
        &self,
        options: CaptureOptions,
        default_level: Level,
        bound: Option<(&str, Option<&str>)>,
        apply_scope_level: bool,
    ) -> (String, Map<String, Value>) {
        let scope = Scope::current();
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
        let scope_tags = scope
            .tags()
            .iter()
            .filter(|(key, _)| key.as_str() != MONITOR_TAG && key.as_str() != SERIES_TAG)
            .map(|(key, value)| (key.clone(), value.clone()));
        for (key, value) in bindings.chain(options.tags).chain(scope_tags) {
            let key = truncate(&key, MAX_TAG_KEY_LENGTH);
            if tags.len() < MAX_TAGS && !tags.contains_key(key) {
                let value = truncate(&value, MAX_TAG_VALUE_LENGTH).to_string();
                tags.insert(key.to_string(), Value::String(value));
            }
        }

        let mut extra = Map::new();
        for (key, value) in scope.extra() {
            extra.insert(key.clone(), json_safe(value.clone(), 1));
        }
        for (key, value) in options.extra {
            extra.insert(key, json_safe(value, 1));
        }

        let mut contexts = default_contexts();
        for (name, value) in scope.contexts() {
            contexts.insert(
                truncate(name, MAX_FIELD_LENGTH).to_string(),
                json_safe(value.clone(), 1),
            );
        }

        let fingerprint = options.fingerprint.or_else(|| {
            scope.fingerprint().map(|parts| {
                parts
                    .iter()
                    .take(MAX_FINGERPRINT_PARTS)
                    .map(|part| truncate(part, MAX_FINGERPRINT_PART_LENGTH).to_string())
                    .collect()
            })
        });

        let scope_level = if apply_scope_level {
            scope.level()
        } else {
            None
        };
        let level = options.level.or(scope_level).unwrap_or(default_level);

        let event_id = new_event_id();
        let mut event = Map::new();
        event.insert("event_id".into(), json!(event_id));
        event.insert(
            "timestamp".into(),
            json!(format_timestamp(SystemTime::now())),
        );
        event.insert("platform".into(), json!("native"));
        event.insert("level".into(), json!(level.as_str()));
        event.insert(
            "server_name".into(),
            json!(truncate(&server_name(), MAX_FIELD_LENGTH)),
        );
        event.insert("tags".into(), Value::Object(tags));
        event.insert("extra".into(), Value::Object(extra));
        event.insert("contexts".into(), Value::Object(contexts));
        event.insert("sdk".into(), sdk_info());
        let mut user = scope.user().and_then(User::to_value);
        if self.config.send_default_pii() {
            if let Some(ip) = scope.client_ip() {
                if let Some(Value::Object(ref mut map)) = user {
                    map.entry("ip_address".to_string()).or_insert_with(|| {
                        Value::String(truncate(ip, MAX_FIELD_LENGTH).to_string())
                    });
                }
            }
        }
        if let Some(user) = user {
            event.insert("user".into(), user);
        }
        if !scope.breadcrumbs().is_empty() {
            let values: Vec<Value> = scope
                .breadcrumbs()
                .iter()
                .map(Breadcrumb::to_value)
                .collect();
            event.insert("breadcrumbs".into(), json!({"values": values}));
        }
        if let Some(transaction) = scope.transaction() {
            event.insert(
                "transaction".into(),
                json!(truncate(transaction, MAX_FIELD_LENGTH)),
            );
        }
        if let Some(fingerprint) = fingerprint {
            event.insert("fingerprint".into(), json!(fingerprint));
        }
        if let Some(request) = scope.request() {
            event.insert("request".into(), json_safe(request.clone(), 1));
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

#[cfg(feature = "anyhow")]
impl Client {
    /// Send an [`anyhow::Error`] event with its chain of causes (at most 10,
    /// oldest cause first).
    ///
    /// When the error carries a captured backtrace (for example with
    /// `RUST_LIB_BACKTRACE=1`), those frames are used instead of the capture
    /// call site. Returns the event id, or `None` when the event was not
    /// queued.
    pub fn capture_anyhow(&self, error: &anyhow::Error, options: CaptureOptions) -> Option<String> {
        guarded(|| self.send_anyhow(error, options, None))
    }

    fn send_anyhow(
        &self,
        error: &anyhow::Error,
        options: CaptureOptions,
        bound: Option<(&str, Option<&str>)>,
    ) -> Option<String> {
        if !self.transport.ready() {
            return None;
        }
        let backtrace = error.backtrace();
        let frames = if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
            stack::anyhow_frames(backtrace)
        } else {
            stack::frames(&Backtrace::force_capture(), false)
        };
        let text = display_text(error);
        let mut frames = Some(frames);
        let mut values = Vec::new();
        for cause in error.chain().take(MAX_CHAINED_ERRORS) {
            let value = display_text(cause);
            let name = anyhow_type_name(cause, &value);
            values.push(exception_value(
                &name,
                None,
                &value,
                Mechanism::MANUAL,
                frames.take().unwrap_or_default(),
            ));
        }
        values.reverse();
        let (event_id, mut event) = self.base_event(options, Level::Error, bound, true);
        event.insert("exception".into(), json!({"values": values}));
        let event_id = self.submit(event_id, event)?;
        remember_captured(&text);
        Some(event_id)
    }
}

#[cfg(feature = "anyhow")]
impl Monitor {
    /// [`Client::capture_anyhow`] bound to this monitor and its environment.
    pub fn capture_anyhow(&self, error: &anyhow::Error, options: CaptureOptions) -> Option<String> {
        guarded(|| {
            let bound = Some((self.key(), self.env()));
            self.client().send_anyhow(error, options, bound)
        })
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
    with_in_sdk(|| {
        with_sdk_formatting(|| panic::catch_unwind(AssertUnwindSafe(capture))).unwrap_or_else(
            |_| {
                log::warn!("Cronitor could not capture an event: the capture panicked.");
                None
            },
        )
    })
}

/// One entry of `exception.values`. `frames` are oldest call first.
pub(crate) fn exception_value(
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
    let full = unboxed(std::any::type_name::<E>());
    if full.starts_with("dyn ") {
        return (None, debug_type_name(error));
    }
    let (module, name) = split_type_name(full);
    (module, name.to_string())
}

/// A type name without leading `&` and `Box<..>` wrappers.
fn unboxed(mut full: &str) -> &str {
    loop {
        full = full.trim_start_matches('&');
        match full
            .strip_prefix("alloc::boxed::Box<")
            .and_then(|inner| inner.strip_suffix('>'))
        {
            Some(inner) => full = inner,
            None => return full,
        }
    }
}

/// Split `std::io::error::Error` into `std::io::error` and `Error`. Generic
/// arguments stay with the name.
fn split_type_name(full: &str) -> (Option<&str>, &str) {
    let full = full.trim_start_matches('&');
    let path_end = full.find('<').unwrap_or(full.len());
    match full[..path_end].rfind("::") {
        Some(at) => (Some(&full[..at]), &full[at + 2..]),
        None => (None, full),
    }
}

/// Capture up to `max_bytes` of `error`'s `Debug` output without letting panics
/// escape or trigger the global panic hook.
fn debug_prefix<E: Debug + ?Sized>(error: &E, max_bytes: usize) -> (String, bool) {
    struct Bounded {
        buf: String,
        max_bytes: usize,
        truncated: bool,
    }

    impl Write for Bounded {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let remaining = self.max_bytes.saturating_sub(self.buf.len());
            if text.len() > remaining {
                let mut end = remaining;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                self.buf.push_str(&text[..end]);
                self.truncated = true;
                return Err(fmt::Error);
            }
            self.buf.push_str(text);
            Ok(())
        }
    }

    let mut out = Bounded {
        buf: String::new(),
        max_bytes,
        truncated: false,
    };
    with_sdk_formatting(|| {
        let _ = panic::catch_unwind(AssertUnwindSafe(|| {
            let _ = write!(out, "{error:?}");
        }));
    });
    (out.buf, out.truncated)
}

fn leading_type_word(text: &str) -> String {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    match &text[..end] {
        "" => "Error".to_string(),
        name => name.to_string(),
    }
}

/// The first word of an error's `Debug` form, which for a derived `Debug` is
/// the name of the type or of the enum variant. `Error` when there is none.
pub(crate) fn debug_type_name<E: Debug + ?Sized>(error: &E) -> String {
    let (prefix, _) = debug_prefix(error, 2 * MAX_TYPE_LENGTH);
    leading_type_word(&prefix)
}

/// Like [`debug_type_name`], but returns `"Error"` when `Debug` matches
/// `Display` (such as display-only `anyhow` context strings).
#[cfg(feature = "anyhow")]
fn anyhow_type_name<E: Debug + ?Sized>(error: &E, display: &str) -> String {
    let limit = display.len().max(2 * MAX_TYPE_LENGTH);
    let (debug, truncated) = debug_prefix(error, limit);
    if !truncated && debug == display {
        return "Error".to_string();
    }
    leading_type_word(&debug)
}

pub(crate) fn json_safe(value: Value, depth: usize) -> Value {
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

fn default_contexts() -> Map<String, Value> {
    static DEFAULTS: OnceLock<Map<String, Value>> = OnceLock::new();
    DEFAULTS
        .get_or_init(|| {
            let mut contexts = Map::new();
            contexts.insert("os".into(), os_context());
            contexts.insert("device".into(), json!({"arch": std::env::consts::ARCH}));
            contexts.insert("runtime".into(), json!({"name": "rust"}));
            contexts
        })
        .clone()
}

fn os_context() -> Value {
    let mut os = Map::new();
    os.insert("name".into(), json!(std::env::consts::OS));

    #[cfg(target_os = "linux")]
    {
        if let Ok(release) = std::fs::read_to_string("/etc/os-release") {
            if let Some(version) = parse_os_release(&release) {
                os.insert(
                    "version".into(),
                    json!(truncate(&version, MAX_FIELD_LENGTH)),
                );
            }
        }
        if let Ok(kernel) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            let kernel = kernel.trim();
            if !kernel.is_empty() {
                os.insert(
                    "kernel_version".into(),
                    json!(truncate(kernel, MAX_FIELD_LENGTH)),
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(plist) =
            std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
        {
            if let Some(version) = parse_macos_product_version(&plist) {
                os.insert("version".into(), json!(truncate(version, MAX_FIELD_LENGTH)));
            }
        }
    }

    Value::Object(os)
}

#[allow(dead_code)]
fn parse_macos_product_version(plist: &str) -> Option<&str> {
    let (_, after_key) = plist.split_once("<key>ProductVersion</key>")?;
    let (_, after_open) = after_key.split_once("<string>")?;
    let (value, _) = after_open.split_once("</string>")?;
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

#[allow(dead_code)]
fn parse_os_release(text: &str) -> Option<String> {
    let mut version_id = None;
    let mut pretty_name = None;
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "VERSION_ID" => version_id = Some(value.to_string()),
            "PRETTY_NAME" => pretty_name = Some(value.to_string()),
            _ => {}
        }
    }
    version_id.or(pretty_name)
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

    #[test]
    fn parse_os_release_prefers_version_id_then_pretty_name() {
        let ubuntu = "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04 LTS\"\n";
        assert_eq!(parse_os_release(ubuntu).as_deref(), Some("24.04"));
        let arch = "NAME=\"Arch Linux\"\nPRETTY_NAME=\"Arch Linux\"\n";
        assert_eq!(parse_os_release(arch).as_deref(), Some("Arch Linux"));
        assert_eq!(parse_os_release(""), None);
    }

    #[test]
    fn parse_macos_product_version_extracts_version_string() {
        let plist = "\
<dict>
\t<key>ProductName</key>
\t<string>macOS</string>
\t<key>ProductVersion</key>
\t<string>15.3.1</string>
</dict>";
        assert_eq!(parse_macos_product_version(plist), Some("15.3.1"));
        assert_eq!(parse_macos_product_version("<dict></dict>"), None);
    }

    #[test]
    fn scope_request_slot_merges_into_event() {
        let client = Client::new(crate::Config::new());
        let (_, event) = crate::scope::with_scope(
            |scope| {
                scope.set_request(Some(json!({"method": "POST", "url": "/orders"})));
            },
            || client.base_event(CaptureOptions::new(), Level::Info, None, true),
        );
        assert_eq!(
            event["request"],
            json!({"method": "POST", "url": "/orders"})
        );
    }
}
