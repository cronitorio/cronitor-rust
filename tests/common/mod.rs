//! Helpers shared by the integration tests.
#![allow(dead_code)]

use std::sync::{Mutex, MutexGuard, Once};

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LOCK: Mutex<()> = Mutex::new(());

struct Recorder;

impl log::Log for Recorder {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // httpmock logs the requests it receives, credentials included
        if !record.target().starts_with("monitorio") && !record.target().starts_with("cronitor") {
            return;
        }
        let line = format!("{} {}", record.level(), record.args());
        LINES.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }

    fn flush(&self) {}
}

/// Record every line this crate logs in this test binary. Hold the returned guard for the
/// whole test: it keeps other log-reading tests out and starts with no lines.
pub fn record_logs() -> MutexGuard<'static, ()> {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&Recorder).expect("no other logger is installed");
        log::set_max_level(log::LevelFilter::Trace);
    });
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    LINES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    guard
}

/// The lines logged since `record_logs`.
pub fn logged() -> Vec<String> {
    LINES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What the build of this test binary can tell about a stack frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    /// `cargo test`: full debug information, nothing inlined.
    Debug,
    /// An optimized build with file names and line numbers, such as
    /// `cargo test --release` with `debug = "line-tables-only"`.
    Lines,
    /// An optimized build without debug information: `cargo test --release`.
    Bare,
}

/// The kind of build this test binary is, found from a backtrace of the
/// standard library, not from this crate.
#[inline(never)]
pub fn build() -> Build {
    if cfg!(debug_assertions) {
        return Build::Debug;
    }
    let stack = std::backtrace::Backtrace::force_capture().to_string();
    if stack.contains("common/mod.rs") || stack.contains("common\\mod.rs") {
        Build::Lines
    } else {
        Build::Bare
    }
}

use std::collections::HashMap;
use std::io::Read;

use httpmock::prelude::*;
use serde_json::Value;

/// One envelope as a collector received it.
#[derive(Debug, Clone)]
pub struct Envelope {
    pub path: String,
    pub headers: HashMap<String, String>,
    pub header: Value,
    pub item: Value,
    pub event: Value,
    pub event_bytes: usize,
    pub received: std::time::Instant,
}

static ENVELOPES: Mutex<Vec<Envelope>> = Mutex::new(Vec::new());

fn header_value(req: &HttpMockRequest, name: &str) -> String {
    req.headers
        .iter()
        .flatten()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// Decode a gzipped envelope with one event item, checking its framing.
pub fn parse_envelope(body: &[u8]) -> (Value, Value, Value, usize) {
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut raw)
        .expect("body is gzip");
    let mut lines = raw.splitn(3, |b| *b == b'\n');
    let header: Value = serde_json::from_slice(lines.next().unwrap()).expect("envelope header");
    let item: Value = serde_json::from_slice(lines.next().unwrap()).expect("item header");
    let rest = lines.next().expect("payload");
    let length = item["length"].as_u64().expect("item header has a length") as usize;
    assert_eq!(rest.len(), length + 1, "payload length");
    assert_eq!(rest[length], b'\n', "payload ends with a newline");
    let event: Value = serde_json::from_slice(&rest[..length]).expect("event JSON");
    (header, item, event, length)
}

fn record_envelope(req: &HttpMockRequest) -> bool {
    let (header, item, event, event_bytes) =
        parse_envelope(req.body.as_deref().unwrap_or_default());
    let headers = req
        .headers
        .iter()
        .flatten()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    ENVELOPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Envelope {
            path: req.path.clone(),
            headers,
            header,
            item,
            event,
            event_bytes,
            received: std::time::Instant::now(),
        });
    true
}

/// Accept envelopes on `path` with `status` and keep them for `envelopes`.
pub fn collect_envelopes<'a>(
    server: &'a MockServer,
    path: &str,
    status: u16,
) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method(POST).path(path).matches(record_envelope);
        then.status(status);
    })
}

/// Like [`collect_envelopes`], for a host that takes `delay` to answer.
pub fn collect_envelopes_slowly<'a>(
    server: &'a MockServer,
    path: &str,
    delay: std::time::Duration,
) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method(POST).path(path).matches(record_envelope);
        then.status(200).delay(delay);
    })
}

/// The envelopes received so far that were sent with `ingest_key`.
pub fn envelopes(ingest_key: &str) -> Vec<Envelope> {
    let needle = format!("sentry_key={ingest_key},");
    ENVELOPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|e| {
            ["authorization", "x-sentry-auth"]
                .iter()
                .any(|name| e.headers.get(*name).is_some_and(|v| v.contains(&needle)))
        })
        .cloned()
        .collect()
}

/// The events received so far that were sent with `ingest_key`.
pub fn events(ingest_key: &str) -> Vec<Value> {
    envelopes(ingest_key).into_iter().map(|e| e.event).collect()
}
