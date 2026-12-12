//! Error and message capture.
//!
//! Events are bound to a monitor and a run with the reserved tags
//! `cronitor.monitor` and `cronitor.series`. Inside [`Client::job`] both are
//! filled in for captures made on the job's thread.

use std::any::{Any, TypeId};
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

use crate::before_send::EventKind;
use crate::ingest::{format_timestamp, sdk_info, TRIMMED};
use crate::scope::{Breadcrumb, Scope, User};
use crate::scrub::scrubbed;
use crate::stack::{self, Recorded};
use crate::util::{display_text, in_sdk_formatting, truncate, with_in_sdk, with_sdk_formatting};
use crate::{Client, Monitor};

const MONITOR_TAG: &str = "cronitor.monitor";
const SERIES_TAG: &str = "cronitor.series";

const MAX_VALUE_LENGTH: usize = 4000;
pub(crate) const MAX_MESSAGE_LENGTH: usize = 4000;
/// How much of a text is scrubbed for credentials: more than any field of
/// an event keeps after it is cut.
pub(crate) const SCRUB_LIMIT: usize = 16 * MAX_MESSAGE_LENGTH;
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
/// The server keeps the first 50 values of `extra`; one is left for `_trimmed`.
const MAX_EXTRA_VALUES: usize = 49;
/// The server keeps this many characters of an `extra` value.
const MAX_EXTRA_VALUE_LENGTH: usize = 1000;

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
    ///
    /// Monitor.io keeps 1000 characters of a value, counting the JSON text of
    /// a value that is not a string, and 50 values. A longer value is cut to
    /// that and at most 49 values are sent; `extra._trimmed` then says what
    /// was cut.
    pub fn extra(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.extra.push((key.into(), value.into()));
        self
    }

    /// Group the event by these parts instead of Monitor.io's default grouping.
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
    /// The latest panic on this thread that the panic hook saw and did not
    /// send itself, and its stack.
    static PANIC_STACK: RefCell<Option<(PanicId, Backtrace)>> = const { RefCell::new(None) };
    /// True while our panic hook is executing `on_panic`; suppresses SDK logging.
    static IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
    /// True while an outer copy of our panic hook is handling the current panic.
    static PANIC_HANDLED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn in_panic_hook() -> bool {
    IN_PANIC_HOOK.try_with(Cell::get).unwrap_or(false)
}

/// What tells one panic from another: the type of its payload and, when the
/// payload is text, the message.
///
/// The panic hook records a stack, and the job wrapper later catches a
/// payload. They need not be the same panic: `resume_unwind` runs no hook,
/// so a job that re-raises the panic of a worker thread would otherwise get
/// the stack of an earlier panic that it had caught itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PanicId {
    payload: TypeId,
    message: Option<String>,
}

impl PanicId {
    pub(crate) fn of(payload: &(dyn Any + Send)) -> Self {
        let message = if let Some(text) = payload.downcast_ref::<&str>() {
            Some((*text).to_string())
        } else {
            payload.downcast_ref::<String>().cloned()
        };
        Self {
            payload: payload.type_id(),
            message,
        }
    }

    /// The panic message, when the payload is a `&str` or a `String`.
    pub(crate) fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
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
    forget_panic_stack();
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
        if !self.entered {
            return;
        }
        let last = JOBS.try_with(|jobs| {
            jobs.try_borrow_mut().is_ok_and(|mut jobs| {
                jobs.pop();
                jobs.is_empty()
            })
        });
        // an outer job may still want the stack of the panic passing through
        if last == Ok(true) {
            forget_panic_stack();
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

/// The text of a panic event: the message of the panic, or a placeholder
/// when its payload is not text. Inside a job the placeholder is the one
/// that the job wrapper sends in its `fail` ping.
fn panic_message(panic: &PanicId, in_job: bool) -> String {
    match panic.message() {
        Some(message) => message.to_string(),
        None if in_job => "job panicked".to_string(),
        None => "Box<dyn Any>".to_string(),
    }
}

/// Whether the panic hook waits, up to [`JOB_FLUSH_TIMEOUT`], for the event
/// it queued to be sent.
///
/// It waits only where the process is about to end, so the event would be
/// lost: in a build with `panic = "abort"`, and on the main thread, where a
/// panic that nothing catches ends the process. Any other thread goes on
/// after a caught panic (the worker of a server or of an async runtime),
/// and holding it for a slow ingest host would hold its other work. Inside
/// a job that captures its failure the job wrapper waits, after its `fail`
/// ping (`job_waits`).
fn hook_waits(thread_name: Option<&str>, job_waits: bool) -> bool {
    cfg!(panic = "abort") || (thread_name == Some("main") && !job_waits)
}

/// What the one panic hook of this crate does for a panic on this thread.
///
/// With a client for panics it sends the event, with the stack of the
/// panic. Without one, inside a job that captures its failure, it records
/// the stack for [`Client::capture_job_failure`], which then sends the event.
fn on_panic(payload: &(dyn Any + Send)) {
    // what the hook logs is the SDK's own: the logging integrations skip it
    with_in_sdk(|| on_panic_inner(payload));
}

fn on_panic_inner(payload: &(dyn Any + Send)) {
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
    let panic = PanicId::of(payload);
    if let Some(client) = client {
        let message = panic_message(&panic, in_job);
        // Walking the stack is all that happens here; the sending thread
        // looks up the function names and reads the source lines.
        let stack = Recorded::of_panic(
            Backtrace::force_capture(),
            stack::Rules::new(&client.config),
        );
        let values = [exception_value("panic", None, &message, Mechanism::PANIC)];
        let (event_id, mut event) =
            client.base_event(CaptureOptions::new(), Level::Fatal, None, false);
        event.insert("exception".into(), json!({"values": values}));
        if client
            .submit(event_id, event, Some(stack), EventKind::Panic)
            .is_some()
        {
            remember_captured(&message);
            // The wait itself asks for the current thread too, to park it.
            if hook_waits(thread::current().name(), job_wants_stack) {
                // What became of the event is for the next `Client::flush` to tell.
                client.transport.wait_until_handled(JOB_FLUSH_TIMEOUT);
            }
            return;
        }
    }
    if job_wants_stack {
        let recorded = (panic, Backtrace::force_capture());
        let _ = PANIC_STACK
            .try_with(|slot| slot.try_borrow_mut().map(|mut slot| *slot = Some(recorded)));
    }
}

/// Wait up to `timeout` for the client of the panic hook to send what it
/// has queued.
fn wait_for_panic_event(timeout: Duration) {
    let client = panic_client()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .client()
        .cloned();
    if let Some(client) = client {
        client.transport.wait_until_handled(timeout);
    }
}

/// The stack that the panic hook recorded on this thread, when it is the
/// stack of `panic`. The record is dropped either way.
fn take_panic_stack(panic: &PanicId) -> Option<Backtrace> {
    let (recorded, stack) = PANIC_STACK
        .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
        .ok()
        .flatten()?;
    (recorded == *panic).then_some(stack)
}

fn forget_panic_stack() {
    let _ = PANIC_STACK.try_with(|slot| slot.try_borrow_mut().map(|mut slot| slot.take()));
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
    /// The job returned an error.
    Error {
        /// The `std::any::type_name` of the error.
        type_name: &'static str,
        /// The text of the error with its causes, when it prints them in
        /// its alternate form (`{:#}`).
        causes: Option<String>,
    },
    /// The job panicked with this payload.
    Panic(PanicId),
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
    /// that called this method. A `dyn Error` has no type name at run time:
    /// it is named after the type or enum variant that its `Debug` form
    /// starts with (`ParseIntError { kind: InvalidDigit }`), and `Error`
    /// when that form starts with anything else, such as the words of a
    /// message. Pass a boxed or `anyhow` error as `&*error`:
    ///
    /// ```
    /// use monitorio::{CaptureOptions, Client, Config};
    ///
    /// let client = Client::new(Config::new());
    /// let error: Box<dyn std::error::Error + Send + Sync> = "disk full".into();
    /// client.capture_error(&*error, CaptureOptions::new());
    /// ```
    ///
    /// (`error.as_ref()` does not compile for an `anyhow::Error`, which has
    /// more than one `AsRef`.)
    ///
    /// The event is sent from a background thread; this call never blocks on
    /// the network and never panics. The stack is only recorded here: the
    /// background thread looks up its function names and source lines,
    /// which takes 100 ms and more the first time in a process.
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
        let stack = Recorded::here(stack::Rules::new(&self.config));
        let (module, name) = type_of(error);
        let text = display_text(error);
        let mut values = vec![exception_value(&name, module, &text, Mechanism::MANUAL)];
        let mut cause = error.source();
        while let Some(error) = cause.filter(|_| values.len() < MAX_CHAINED_ERRORS) {
            values.push(exception_value(
                &debug_type_name(error),
                None,
                &display_text(error),
                Mechanism::MANUAL,
            ));
            cause = error.source();
        }
        values.reverse();
        let (event_id, mut event) = self.base_event(options, Level::Error, bound, true);
        event.insert("exception".into(), json!({"values": values}));
        let event_id = self.submit(event_id, event, Some(stack), EventKind::Error)?;
        remember_captured(&text);
        Some(event_id)
    }

    /// Send the error or panic that failed the job running on this thread as
    /// an unhandled event, then wait a bounded time for it to be sent.
    ///
    /// Sends nothing when no ingest key is set, or when an error with the
    /// same text was sent during this run of the job. `text` is the `Display`
    /// text of the error or the panic message. The value of the event is
    /// that text, or the error's text with its causes when it has one.
    pub(crate) fn capture_job_failure(
        &self,
        failure: Failure,
        text: &str,
        monitor: &str,
        series: &str,
        env: Option<&str>,
    ) {
        // The panic hook has sent the event of a panic already, on whichever
        // client it sends with, and left the waiting to this method.
        let sent_by_hook = matches!(failure, Failure::Panic(_)) && captured_in_job(text);
        let event_id = guarded(|| {
            if !self.transport.configured() || captured_in_job(text) || !self.transport.ready() {
                return None;
            }
            let rules = stack::Rules::new(&self.config);
            // A panic was not handled by the job: it ends the thread unless
            // something above the job catches it.
            let level = match failure {
                Failure::Error { .. } => Level::Error,
                Failure::Panic(_) => Level::Fatal,
            };
            let mut value = text;
            let (module, name, stack) = match &failure {
                Failure::Error { type_name, causes } => {
                    let (module, name) = match unboxed(type_name) {
                        dynamic if dynamic.starts_with("dyn ") => (None, "Error"),
                        concrete => split_type_name(concrete),
                    };
                    value = causes.as_deref().unwrap_or(text);
                    (module, name, Recorded::here(rules))
                }
                Failure::Panic(panic) => {
                    let stack = match take_panic_stack(panic) {
                        Some(stack) => Recorded::of_panic(stack, rules),
                        None => Recorded::here(rules),
                    };
                    (None, "panic", stack)
                }
            };
            let values = [exception_value(name, module, value, Mechanism::JOB)];
            let options = CaptureOptions::new().series(series);
            let (event_id, mut event) =
                self.base_event(options, level, Some((monitor, env)), false);
            event.insert("exception".into(), json!({"values": values}));
            let event_id = self.submit(event_id, event, Some(stack), EventKind::JobFailure)?;
            remember_captured(text);
            Some(event_id)
        });
        if event_id.is_some() {
            self.transport.wait_until_handled(JOB_FLUSH_TIMEOUT);
        } else if sent_by_hook {
            wait_for_panic_event(JOB_FLUSH_TIMEOUT);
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
    /// when that was done in time and Monitor.io accepted every event queued
    /// since the last call of `flush` on this client or a clone of it.
    ///
    /// It returns `false` when the timeout passed first, and when an event
    /// was lost: dropped because the queue was full or Monitor.io was rate
    /// limiting, rejected, or not delivered. Lost events are not sent again;
    /// the reason is logged. With no ingest key nothing is queued and the
    /// result is `true`.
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
            json!({"formatted": scrubbed(message, SCRUB_LIMIT, MAX_MESSAGE_LENGTH)}),
        );
        self.submit(event_id, event, None, EventKind::Message)
    }

    /// Queue an event. `stack` is the stack of its newest exception, for
    /// the sending thread to turn into frames.
    fn submit(
        &self,
        event_id: String,
        event: Map<String, Value>,
        stack: Option<Recorded>,
        kind: EventKind,
    ) -> Option<String> {
        self.transport
            .submit_event(&event_id, Value::Object(event), stack, kind)
            .then_some(event_id)
    }

    #[cfg(any(feature = "tracing", feature = "log", feature = "actix"))]
    /// Captures an event made by an integration (a log record, a `tracing`
    /// event or an actix error). With `tracing_stack` the stack of the caller goes to the newest
    /// exception, without the frames of `tracing` and of this crate.
    pub(crate) fn capture_integration_event(
        &self,
        level: Level,
        logger: Option<&str>,
        message: Option<&str>,
        extra: Map<String, Value>,
        exceptions: Option<Vec<Value>>,
        tracing_stack: bool,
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
                    json!({"formatted": scrubbed(message, SCRUB_LIMIT, MAX_MESSAGE_LENGTH)}),
                );
            }
            let mut kind = EventKind::Message;
            let mut has_exceptions = false;
            if let Some(values) = exceptions.filter(|v| !v.is_empty()) {
                event.insert("exception".into(), json!({"values": values}));
                kind = EventKind::Error;
                has_exceptions = true;
            }
            #[cfg(feature = "tracing")]
            let stack = (tracing_stack && has_exceptions)
                .then(|| Recorded::of_tracing(stack::Rules::new(&self.config)));
            #[cfg(not(feature = "tracing"))]
            let stack = {
                let _ = (tracing_stack, has_exceptions);
                None
            };
            self.submit(event_id, event, stack, kind)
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

        // The values of this capture come first: they win over the scope's
        // for a key, and for a place among the values that are sent.
        let mut pairs = options.extra;
        let scope_extra: Vec<(String, Value)> = scope
            .extra()
            .iter()
            .filter(|(key, _)| !pairs.iter().any(|(own, _)| own == *key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        pairs.extend(scope_extra);
        let extra = bounded_extra(pairs);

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
    ///
    /// The error owns that backtrace, so its function names are looked up
    /// by this call, on the caller's thread: 100 ms and more the first time
    /// in a process. An error without a backtrace costs what
    /// [`Client::capture_error`] costs.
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
        let rules = stack::Rules::new(&self.config);
        let stack = match Recorded::of_anyhow(error.backtrace(), rules.clone()) {
            Some(stack) => stack,
            None => Recorded::here(rules),
        };
        let text = display_text(error);
        let mut values = Vec::new();
        for cause in error.chain().take(MAX_CHAINED_ERRORS) {
            let value = display_text(cause);
            let name = anyhow_type_name(cause, &value);
            values.push(exception_value(&name, None, &value, Mechanism::MANUAL));
        }
        // the stack goes to the last value: the error itself, not a cause
        values.reverse();
        let (event_id, mut event) = self.base_event(options, Level::Error, bound, true);
        event.insert("exception".into(), json!({"values": values}));
        let event_id = self.submit(event_id, event, Some(stack), EventKind::Error)?;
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
                log::warn!("Monitor.io could not capture an event: the capture panicked.");
                None
            },
        )
    })
}

/// One entry of `exception.values`, without its stack.
pub(crate) fn exception_value(
    name: &str,
    module: Option<&str>,
    value: &str,
    mechanism: Mechanism,
) -> Value {
    let mut out = Map::new();
    out.insert("type".into(), json!(truncate(name, MAX_TYPE_LENGTH)));
    out.insert(
        "value".into(),
        json!(scrubbed(value, SCRUB_LIMIT, MAX_VALUE_LENGTH)),
    );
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

/// The name that `text`, the start of a `Debug` form, begins with when it
/// is one a derived `Debug` writes for a type or an enum variant: an
/// identifier with an uppercase first letter, followed by ` {`, by `(` or
/// by nothing.
///
/// Anything else is `Error`. A `Debug` that forwards to `Display` starts
/// with a word of the message (`user 12345 not found`), and a type named
/// after it would make a group for every message.
fn leading_type_word(text: &str) -> String {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(end);
    // a longer word may go on after the text that was kept
    let whole = name.len() <= MAX_TYPE_LENGTH;
    let ends = rest.is_empty() || rest.starts_with(" {") || rest.starts_with('(');
    if whole && ends && name.starts_with(char::is_uppercase) {
        name.to_string()
    } else {
        "Error".to_string()
    }
}

/// The name of the type or of the enum variant that an error's `Debug` form
/// starts with, or `Error`: see [`leading_type_word`].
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

/// The `extra` of an event, cut to what the server keeps of it: 50 values
/// of at most 1000 characters, where a value that is not text counts as its
/// JSON text. One of the 50 is `_trimmed`, which says what was cut.
fn bounded_extra(pairs: Vec<(String, Value)>) -> Map<String, Value> {
    let mut extra = Map::new();
    let (mut cut, mut left_out) = (0, 0);
    for (key, value) in pairs {
        if extra.len() >= MAX_EXTRA_VALUES && !extra.contains_key(&key) {
            left_out += 1;
            continue;
        }
        let (value, was_cut) = bounded_extra_value(json_safe(value, 1));
        cut += usize::from(was_cut);
        extra.insert(key, value);
    }
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let mut notes = Vec::new();
    if cut > 0 {
        notes.push(format!(
            "{cut} extra value{} cut to {MAX_EXTRA_VALUE_LENGTH} characters",
            plural(cut)
        ));
    }
    if left_out > 0 {
        notes.push(format!(
            "{left_out} extra value{} left out: at most {MAX_EXTRA_VALUES} are sent",
            plural(left_out)
        ));
    }
    if !notes.is_empty() {
        extra.insert(TRIMMED.into(), Value::String(notes.join("; ")));
    }
    extra
}

/// `value` when the server keeps all of it, else the part it keeps. True
/// when it was cut.
fn bounded_extra_value(value: Value) -> (Value, bool) {
    let text = match &value {
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
        _ => return (value, false),
    };
    match text.char_indices().nth(MAX_EXTRA_VALUE_LENGTH) {
        Some((end, _)) => (Value::String(text[..end].to_string()), true),
        None => (value, false),
    }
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

    /// An error whose `Debug` form is this text, as `Display` forwarding gives.
    struct Printed(&'static str);

    impl Debug for Printed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    #[test]
    fn extra_is_cut_to_what_the_server_keeps_and_says_so() {
        let untouched = bounded_extra(vec![
            ("batch".to_string(), json!(42)),
            ("mount".to_string(), json!({"path": "/var"})),
            ("note".to_string(), json!("x".repeat(1000))),
        ]);
        assert_eq!(
            Value::Object(untouched),
            json!({"batch": 42, "mount": {"path": "/var"}, "note": "x".repeat(1000)})
        );

        let list: Vec<u32> = (0..500).collect();
        let cut = bounded_extra(vec![
            ("text".to_string(), json!("\u{e9}".repeat(1001))),
            ("list".to_string(), json!(list)),
            ("small".to_string(), json!(true)),
        ]);
        assert_eq!(cut["text"], "\u{e9}".repeat(1000));
        // a value that is not text is kept as the start of its JSON text,
        // which is what the server would keep of it
        let text = cut["list"].as_str().expect("JSON text");
        assert_eq!(text.chars().count(), 1000);
        assert!(text.starts_with("[0,1,2,3,"), "{text}");
        assert_eq!(cut["small"], true);
        assert_eq!(cut["_trimmed"], "2 extra values cut to 1000 characters");

        let many = (0..60).map(|i| (format!("key{i:02}"), json!(i))).collect();
        let kept = bounded_extra(many);
        assert_eq!(kept.len(), 50, "49 values and the note");
        assert_eq!(kept["key48"], 48);
        assert!(!kept.contains_key("key49"));
        assert_eq!(
            kept["_trimmed"],
            "11 extra values left out: at most 49 are sent"
        );
    }

    #[test]
    fn a_dyn_error_is_named_from_its_debug_form_only_when_that_starts_with_a_type_name() {
        for (debug, name) in [
            ("ParseIntError { kind: InvalidDigit }", "ParseIntError"),
            (
                "Os { code: 2, kind: NotFound, message: \"No such file\" }",
                "Os",
            ),
            ("NotFound(\"orders.csv\")", "NotFound"),
            ("DiskFull", "DiskFull"),
            ("Disk_Full2", "Disk_Full2"),
            // the text of a message, not the name of a type
            ("user 12345 not found", "Error"),
            ("98765 is not a valid id", "Error"),
            ("Connection refused (os error 111)", "Error"),
            ("Timeout: no answer in 5s", "Error"),
            ("Failed to open orders.csv", "Error"),
            ("Import {failed}", "Import"),
            ("Import{failed}", "Error"),
            ("\"plain text\"", "Error"),
            ("_private", "Error"),
            ("", "Error"),
        ] {
            assert_eq!(debug_type_name(&Printed(debug)), name, "{debug}");
        }
        let long = "A".repeat(5000);
        let long: &'static str = Box::leak(long.into_boxed_str());
        assert_eq!(debug_type_name(&Printed(long)), "Error");
    }

    #[test]
    fn a_recorded_panic_stack_is_for_one_panic_and_ends_with_the_job() {
        let panic_of = |message: &str| PanicId::of(&message.to_string());
        let job = enter_job("panic-stack", "1", None, true);
        let who = String::from("job");
        let caught = panic::catch_unwind(|| panic!("caught by the {who}"));
        assert!(caught.is_err());
        assert!(take_panic_stack(&panic_of("another panic")).is_none());

        let caught = panic::catch_unwind(|| panic!("caught by the {who}"));
        let caught = PanicId::of(&*caught.unwrap_err());
        assert_eq!(caught, panic_of("caught by the job"));
        assert_eq!(caught.message(), Some("caught by the job"));
        assert!(take_panic_stack(&caught).is_some());
        assert!(take_panic_stack(&caught).is_none(), "it is taken once");

        // a payload that is not text has no message; its type tells it apart
        assert_eq!(PanicId::of(&7_u8).message(), None);
        assert_ne!(PanicId::of(&7_u8), PanicId::of(&7_u16));
        assert_ne!(PanicId::of(&"text"), panic_of("text"));

        let caught = panic::catch_unwind(|| panic!("left behind"));
        assert!(caught.is_err());
        let recorded = || PANIC_STACK.with(|slot| slot.borrow().is_some());
        assert!(recorded());
        drop(job);
        assert!(!recorded(), "the last job on the thread drops it");
    }

    // with `panic = "abort"` the hook always waits
    #[cfg(not(panic = "abort"))]
    #[test]
    fn the_panic_hook_waits_only_where_the_process_is_about_to_end() {
        assert!(hook_waits(Some("main"), false));
        // a job that captures its failure waits itself, after the fail ping
        assert!(!hook_waits(Some("main"), true));
        for worker in [Some("tokio-runtime-worker"), Some("actix-rt"), None] {
            assert!(!hook_waits(worker, false), "{worker:?}");
            assert!(!hook_waits(worker, true), "{worker:?}");
        }
    }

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
