//! The job wrapper: run/complete/fail telemetry around a closure.

use std::fmt::{Debug, Display};
use std::panic::{self, AssertUnwindSafe};

use serde_json::Value;

use crate::capture::{enter_job, Failure, PanicId, SCRUB_LIMIT};
use crate::http::describe;
use crate::monitor::unix_time;
use crate::scrub::scrubbed;
use crate::util::{causes_text, display_text, with_in_sdk};
use crate::{Client, Monitor, PingOptions, PutOptions, Result, State};

/// Longest message sent with a `complete` or `fail` ping, in characters.
const MAX_PING_MESSAGE: usize = 2000;

/// Options for [`Client::job_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOptions {
    key: String,
    env: Option<String>,
    log_output: bool,
    attributes: Option<Value>,
    capture_exceptions: Option<bool>,
}

impl JobOptions {
    /// Options for the monitor `key` with output logging enabled.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            env: None,
            log_output: true,
            attributes: None,
            capture_exceptions: None,
        }
    }

    /// Send pings for this job with the given environment.
    pub fn env(mut self, env: impl Into<String>) -> Self {
        self.env = Some(env.into());
        self
    }

    /// Whether the closure's return value is sent as the `complete` message
    /// (default `true`).
    pub fn log_output(mut self, log_output: bool) -> Self {
        self.log_output = log_output;
        self
    }

    /// Whether an error or panic that fails this job is captured as an error
    /// event. The default is [`crate::Config::capture_exceptions`].
    pub fn capture_exceptions(mut self, capture_exceptions: bool) -> Self {
        self.capture_exceptions = Some(capture_exceptions);
        self
    }

    /// Monitor attributes (e.g. `schedule`, `notify`) to queue for
    /// [`Client::sync_monitors`]. The monitor key is added automatically.
    pub fn attributes(mut self, attributes: Value) -> Self {
        self.attributes = Some(attributes);
        self
    }
}

impl Client {
    /// Run `f` as a monitored job.
    ///
    /// A `run` ping is sent before the closure is called and a `complete`
    /// ping (with the `Debug` form of the return value as the message) or a
    /// `fail` ping (with the error's `Display` form) after it returns, each
    /// with a `duration` metric. The closure's result is returned unchanged.
    /// A panic inside the closure sends a `fail` ping and then resumes.
    ///
    /// Ping failures are logged and never affect the returned result.
    ///
    /// # Error tracking
    ///
    /// With an ingest key ([`crate::Config::with_ingest_key`]) a job that
    /// fails also sends one unhandled error event after its `fail` ping, bound
    /// to the same monitor and run. The wrapper waits up to 2 seconds for
    /// that event to be sent before it returns. For an `Err` the event has
    /// the type name and `Display` text of the error and the stack of the
    /// code that called the job and the level `error`; for a panic it has
    /// the stack of the panic and the level `fatal`.
    /// A panic that the closure passes on with `std::panic::resume_unwind`,
    /// such as the panic of a thread it joined, has no stack of its own on
    /// this thread: its event has the stack of the code that called the job.
    ///
    /// The wrapper knows the error only as `Display`, so the event has one
    /// exception and not the error's `source()` chain. An error that prints
    /// its causes in the alternate form, as `anyhow::Error` does with
    /// `{:#}` (`import failed: read orders.csv: No such file`), has that
    /// text as the value of the event; the `fail` ping keeps the short
    /// text. To send the causes as exceptions of their own, pass the error
    /// to [`Client::capture_error`] in the closure before returning it.
    ///
    /// An error with the same text that the closure passed to
    /// [`Client::capture_error`] on this thread, or that an inner job sent, is
    /// not sent again. Turn this off with
    /// [`JobOptions::capture_exceptions`] or
    /// [`crate::Config::with_capture_exceptions`].
    ///
    /// Captures made on the job's thread while it runs are bound to its
    /// monitor and run. Other threads are not: pass
    /// [`crate::CaptureOptions::monitor`] and
    /// [`crate::CaptureOptions::series`] there.
    pub fn job<T, E, F>(&self, key: impl Into<String>, f: F) -> std::result::Result<T, E>
    where
        F: FnOnce() -> std::result::Result<T, E>,
        T: Debug,
        E: Display,
    {
        self.job_with(JobOptions::new(key), f)
    }

    /// [`Client::job`] with explicit [`JobOptions`].
    pub fn job_with<T, E, F>(&self, options: JobOptions, f: F) -> std::result::Result<T, E>
    where
        F: FnOnce() -> std::result::Result<T, E>,
        T: Debug,
        E: Display,
    {
        if let Some(attributes) = options.attributes {
            self.queue_monitor_attributes(&options.key, attributes);
        }
        let mut monitor = self.monitor(options.key);
        if let Some(env) = options.env {
            monitor = monitor.with_env(env);
        }

        let capture = options
            .capture_exceptions
            .unwrap_or_else(|| self.config.capture_exceptions())
            && self.transport.configured();
        let start = unix_time();
        let series = start.to_string();
        let running = enter_job(monitor.key(), &series, monitor.env(), capture);
        send_ping(&monitor, PingOptions::new().state(State::Run).series(start));

        let outcome = panic::catch_unwind(AssertUnwindSafe(f));
        let duration = unix_time() - start;
        let finish = |state: State, message: Option<String>| {
            let mut opts = PingOptions::new()
                .state(state)
                .series(start)
                .metric("duration", duration);
            if let Some(message) = message {
                opts = opts.message(scrubbed(&message, SCRUB_LIMIT, MAX_PING_MESSAGE));
            }
            send_ping(&monitor, opts);
        };

        match outcome {
            Ok(Ok(out)) => {
                let message = options.log_output.then(|| format!("{out:?}"));
                finish(State::Complete, message);
                Ok(out)
            }
            Ok(Err(err)) => {
                let text = display_text(&err);
                finish(State::Fail, Some(text.clone()));
                if capture {
                    let failure = Failure::Error {
                        type_name: std::any::type_name::<E>(),
                        causes: causes_text(&err, &text),
                    };
                    self.capture_job_failure(failure, &text, monitor.key(), &series, monitor.env());
                }
                Err(err)
            }
            Err(payload) => {
                let panic = PanicId::of(&*payload);
                let message = panic.message().unwrap_or("job panicked").to_string();
                finish(State::Fail, Some(message.clone()));
                if capture {
                    self.capture_job_failure(
                        Failure::Panic(panic),
                        &message,
                        monitor.key(),
                        &series,
                        monitor.env(),
                    );
                }
                drop(running);
                panic::resume_unwind(payload)
            }
        }
    }

    /// Queue monitor `attributes` for `key` to be sent by
    /// [`Client::sync_monitors`]. Attributes queued earlier for the same key
    /// are replaced.
    pub fn queue_monitor_attributes(&self, key: &str, attributes: Value) {
        let mut attributes = match attributes {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        attributes.insert("key".into(), Value::String(key.to_string()));
        let mut pending = self
            .pending_attributes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.retain(|m| m.get("key").and_then(Value::as_str) != Some(key));
        pending.push(Value::Object(attributes));
    }

    /// Monitor attributes queued by [`Client::job_with`] and
    /// [`Client::queue_monitor_attributes`] that have not been synced yet.
    pub fn pending_attributes(&self) -> Vec<Value> {
        self.pending_attributes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Send queued monitor attributes to Cronitor with [`Client::put`] and
    /// clear the queue. Does nothing when the queue is empty.
    ///
    /// Call this once at startup (after your jobs are registered) or from
    /// a deploy step; requires an API key with `monitor:write` privileges.
    pub fn sync_monitors(&self) -> Result<()> {
        let pending = std::mem::take(
            &mut *self
                .pending_attributes
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        if pending.is_empty() {
            return Ok(());
        }
        match self.put(&pending, PutOptions::new()) {
            Ok(_) => Ok(()),
            Err(err) => {
                // Put the attributes back so a later sync can retry.
                let mut queue = self
                    .pending_attributes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut restored = pending;
                restored.append(&mut queue);
                *queue = restored;
                Err(err)
            }
        }
    }
}

/// Send a ping for the job wrapper. A failure is logged and goes no further.
fn send_ping(monitor: &Monitor, options: PingOptions) {
    let state = options.state_name();
    if let Err(err) = monitor.ping(options) {
        let mut reason = describe(&err);
        if let Some(api_key) = monitor.api_key().filter(|k| !k.is_empty()) {
            reason = reason.replace(api_key, "<api key>");
        }
        with_in_sdk(|| {
            log::error!(
                "Cronitor could not send the {state} ping for '{}': {reason}",
                monitor.key()
            );
        });
    }
}
