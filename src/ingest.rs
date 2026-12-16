//! Envelope encoding and background transport for error and message events.
//!
//! Events use the Sentry envelope format and are posted to `/e` under
//! [`crate::Config::ingest_url`] or, when that host does not answer, the
//! next host of its region, authenticated with the ingest key. One
//! worker thread per client sends them from a bounded queue, so callers never
//! wait for the network and never see a transport error.

use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};

use crate::before_send::{BeforeSend, EventHint, EventKind};
use crate::hosts::{ingest_hosts, Fallback};
use crate::http::{describe_transport, user_agent};
use crate::stack::Recorded;
use crate::util::{with_in_sdk, Secret};
use crate::Config;

pub(crate) const SDK_NAME: &str = "monitorio-rust";
pub(crate) const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Larger events are trimmed to this: 200 KB of event JSON, as in every
/// Monitor.io SDK. The server drops breadcrumbs, `contexts` and `extra` from
/// an envelope that does not fit one message of its queue, without a trace;
/// trimmed here, the event says what it lost.
pub(crate) const MAX_EVENT_BYTES: usize = 200 * 1000;
/// The compressed size that events are trimmed to. The server passes an
/// envelope on as it is when its compressed body fits one message of its
/// queue, about 180 KiB; a larger one is rebuilt there and loses `extra`.
const MAX_COMPRESSED_BYTES: usize = 170 * 1024;
/// The key in `extra` that says what was cut from an event.
pub(crate) const TRIMMED: &str = "_trimmed";
const TRIMMED_FRAMES: usize = 20;
const MAX_RETRY_AFTER: f64 = 60.0;
const MAX_QUEUE_SIZE: usize = 1000;
/// The queue also holds at most about this many bytes of events, counted
/// as JSON before trimming.
const MAX_QUEUE_BYTES: usize = 20 * 1000 * 1000;
/// What an unresolved stack is counted as in [`MAX_QUEUE_BYTES`].
const STACK_BYTES: usize = 8 * 1024;

/// About how many bytes of JSON `value` is, without writing it.
fn json_size(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) => 5,
        Value::Number(_) => 20,
        Value::String(text) => text.len() + 2,
        Value::Array(items) => items.iter().map(|item| json_size(item) + 1).sum::<usize>() + 2,
        Value::Object(map) => {
            map.iter()
                .map(|(key, item)| key.len() + 4 + json_size(item))
                .sum::<usize>()
                + 2
        }
    }
}

/// Where and how one client sends its envelopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub ingest_key: Secret,
    /// The base URLs that take envelopes at `/e`, in the order they are tried.
    pub hosts: Vec<String>,
    /// Holds the ingest key too.
    pub dsn: Secret,
}

impl Credentials {
    /// Credentials for an ingest key and a normalized ingest URL, or `None`
    /// when either cannot be used. An ingest key is a bare token: a value
    /// with `/` or `@` is a URL or a DSN.
    pub(crate) fn new(ingest_key: &str, ingest_url: &str) -> Option<Self> {
        let key = ingest_key.trim();
        if key.is_empty() || key.contains('/') || key.contains('@') {
            return None;
        }
        let (scheme, rest) = ingest_url.trim().split_once("://")?;
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = match rest.find('/') {
            Some(slash) => rest.split_at(slash),
            None => (rest, ""),
        };
        let host = authority.rsplit('@').next().unwrap_or_default();
        if !valid_host(host) {
            return None;
        }
        let path = path.trim_matches('/');
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("/{path}")
        };
        Some(Self {
            ingest_key: Secret::new(key),
            hosts: ingest_hosts(&format!("{scheme}://{host}{prefix}")),
            dsn: Secret::new(format!("{scheme}://{key}@{host}{prefix}/1")),
        })
    }
}

/// True for `name`, `name:port` and `[v6]:port` with a numeric port.
fn valid_host(host: &str) -> bool {
    let (name, port) = match host.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((name, after)) => (name, after.strip_prefix(':')),
            None => return false,
        },
        None => match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        },
    };
    !name.is_empty()
        && !name.contains(char::is_whitespace)
        && port.map_or(true, |p| p.parse::<u16>().is_ok())
}

pub(crate) fn sdk_info() -> Value {
    json!({"name": SDK_NAME, "version": SDK_VERSION})
}

pub(crate) fn auth_header(ingest_key: &str) -> String {
    format!(
        "Sentry sentry_key={ingest_key}, sentry_version=7, sentry_client={SDK_NAME}/{SDK_VERSION}"
    )
}

/// RFC 3339 in UTC with microseconds and a `Z` suffix.
pub(crate) fn format_timestamp(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from a day count, after Howard Hinnant's `civil_from_days`.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60,
        since_epoch.subsec_micros()
    )
}

/// `event` with the frames of `stack` in its newest exception, which is the
/// last of `exception.values`. A stack without frames adds nothing.
fn with_stack(mut event: Value, stack: Option<Recorded>) -> Value {
    let frames = stack.map(|stack| stack.frames()).unwrap_or_default();
    let newest = event
        .get_mut("exception")
        .and_then(|exception| exception.get_mut("values"))
        .and_then(Value::as_array_mut)
        .and_then(|values| values.last_mut())
        .and_then(Value::as_object_mut);
    if let (Some(newest), false) = (newest, frames.is_empty()) {
        newest.insert("stacktrace".into(), json!({"frames": frames}));
    }
    event
}

/// The event as JSON, trimmed to what the server takes whole when possible:
/// at most [`MAX_EVENT_BYTES`], and at most [`MAX_COMPRESSED_BYTES`] when
/// compressed.
///
/// An oversized event loses, until it fits: every frame's source context,
/// then `extra`, then oldest breadcrumbs, then `contexts`, then all but the
/// last 20 frames of each exception. `extra._trimmed` says what was dropped,
/// after what it said before.
pub(crate) fn event_bytes(mut event: Value) -> Option<Vec<u8>> {
    let mut payload = serde_json::to_vec(&event).ok()?;
    let Some(mut limit) = limit_exceeded(&payload) else {
        return Some(payload);
    };
    let earlier = event
        .get("extra")
        .and_then(|extra| extra.get(TRIMMED))
        .and_then(Value::as_str)
        .map(|note| format!("{note}; "))
        .unwrap_or_default();
    let trims: [(&str, Trim); 7] = [
        ("source context dropped", drop_source_context),
        ("extra dropped", drop_extra),
        ("breadcrumbs dropped", drop_breadcrumbs_if_sufficient),
        ("contexts dropped", drop_contexts),
        ("breadcrumbs dropped", drop_breadcrumbs_if_sufficient),
        ("frames cut to the last 20 per exception", keep_last_frames),
        ("breadcrumbs dropped", drop_breadcrumbs_any),
    ];
    let mut dropped: Vec<&str> = Vec::new();
    for (note, trim) in trims {
        if !trim(&mut event) {
            continue;
        }
        if !dropped.contains(&note) {
            dropped.push(note);
        }
        // dropping `extra` drops what its note said was cut from it
        let earlier = match dropped.contains(&"extra dropped") {
            false => earlier.as_str(),
            true => "",
        };
        let note = format!("{earlier}{}: {limit}", dropped.join("; "));
        if let Some(event) = event.as_object_mut() {
            let extra = event.entry("extra").or_insert_with(|| json!({}));
            if !extra.is_object() {
                *extra = json!({});
            }
            extra[TRIMMED] = Value::String(note);
        }
        payload = serde_json::to_vec(&event).ok()?;
        match limit_exceeded(&payload) {
            Some(still) => limit = still,
            None => break,
        }
    }
    Some(payload)
}

/// Which of the server's two limits an event of this JSON is over, if any.
fn limit_exceeded(payload: &[u8]) -> Option<&'static str> {
    if payload.len() > MAX_EVENT_BYTES {
        return Some("event over 200 KB");
    }
    // it cannot be larger compressed than it is, give or take a few bytes
    if payload.len() <= MAX_COMPRESSED_BYTES - 1024 {
        return None;
    }
    match gzip(payload) {
        Some(body) if body.len() <= MAX_COMPRESSED_BYTES - 1024 => None,
        _ => Some("event over 170 KB compressed"),
    }
}

/// Removes part of an event; false when there was nothing to remove.
type Trim = fn(&mut Value) -> bool;

/// Call `edit` on the frame list of every exception value in `event`.
fn each_frame_list(event: &mut Value, mut edit: impl FnMut(&mut Vec<Value>)) {
    let values = event
        .get_mut("exception")
        .and_then(|e| e.get_mut("values"))
        .and_then(Value::as_array_mut);
    for value in values.into_iter().flatten() {
        let frames = value
            .get_mut("stacktrace")
            .and_then(|s| s.get_mut("frames"))
            .and_then(Value::as_array_mut);
        if let Some(frames) = frames {
            edit(frames);
        }
    }
}

fn drop_source_context(event: &mut Value) -> bool {
    let mut dropped = false;
    each_frame_list(event, |frames| {
        for frame in frames.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["pre_context", "post_context"] {
                dropped |= frame.remove(key).is_some();
            }
        }
    });
    dropped
}

fn drop_extra(event: &mut Value) -> bool {
    match event.get_mut("extra").and_then(Value::as_object_mut) {
        Some(extra) if extra.keys().any(|key| key != TRIMMED) => {
            *extra = Map::new();
            true
        }
        _ => false,
    }
}

const DEFAULT_CONTEXTS: [&str; 3] = ["os", "device", "runtime"];

fn drop_breadcrumbs_if_sufficient(event: &mut Value) -> bool {
    drop_breadcrumbs(event, true)
}

/// Drops oldest breadcrumbs until the event fits or none is left.
fn drop_breadcrumbs_any(event: &mut Value) -> bool {
    let mut dropped = false;
    while drop_breadcrumbs(event, false) {
        dropped = true;
        if bytes_over(event) == 0 {
            break;
        }
    }
    dropped
}

/// Room for the `_trimmed` note that is written after a trim step.
const NOTE_ROOM: usize = 256;

/// About how many bytes of JSON `event` has to lose to fit both limits,
/// with room for the `_trimmed` note. For the compressed limit this assumes
/// that what is dropped compresses as well as the rest; the caller checks
/// the result and trims again.
fn bytes_over(event: &Value) -> usize {
    let Ok(payload) = serde_json::to_vec(event) else {
        return 0;
    };
    let over_json = payload.len().saturating_sub(MAX_EVENT_BYTES - NOTE_ROOM);
    let compressed_limit = MAX_COMPRESSED_BYTES - 1024 - NOTE_ROOM;
    if payload.len() <= compressed_limit {
        return over_json;
    }
    let over_compressed = match gzip(&payload) {
        Some(body) if body.len() > compressed_limit => {
            let keep = payload.len() as u128 * compressed_limit as u128 / body.len() as u128;
            payload.len().saturating_sub(keep as usize)
        }
        _ => 0,
    };
    over_json.max(over_compressed)
}

fn drop_breadcrumbs(event: &mut Value, require_sufficient: bool) -> bool {
    let needed = bytes_over(event).max(1);
    let Some(values) = event
        .get_mut("breadcrumbs")
        .and_then(|b| b.get_mut("values"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    if values.is_empty() {
        if let Some(obj) = event.as_object_mut() {
            obj.remove("breadcrumbs");
        }
        return false;
    }
    let mut freed = 0usize;
    let mut drop_count = 0usize;
    for crumb in values.iter() {
        drop_count += 1;
        freed += serde_json::to_vec(crumb).map(|v| v.len() + 1).unwrap_or(0);
        if freed >= needed {
            break;
        }
    }
    if require_sufficient && freed < needed {
        return false;
    }
    values.drain(..drop_count);
    if values.is_empty() {
        if let Some(obj) = event.as_object_mut() {
            obj.remove("breadcrumbs");
        }
    }
    true
}

fn drop_contexts(event: &mut Value) -> bool {
    let needed = bytes_over(event).max(1);
    let Some(contexts) = event.get_mut("contexts").and_then(Value::as_object_mut) else {
        return false;
    };
    if contexts.is_empty() {
        if let Some(obj) = event.as_object_mut() {
            obj.remove("contexts");
        }
        return false;
    }

    let mut non_default: Vec<(String, usize)> = Vec::new();
    let mut defaults: Vec<(String, usize)> = Vec::new();
    for (key, value) in contexts.iter() {
        let bytes = key.len() + 4 + serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0);
        if DEFAULT_CONTEXTS.contains(&key.as_str()) {
            defaults.push((key.clone(), bytes));
        } else {
            non_default.push((key.clone(), bytes));
        }
    }
    non_default.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    defaults.sort_by_key(|entry| std::cmp::Reverse(entry.1));

    let mut freed = 0usize;
    let mut dropped = false;
    for (key, bytes) in non_default {
        contexts.remove(&key);
        freed += bytes;
        dropped = true;
        if freed >= needed {
            break;
        }
    }
    if freed < needed {
        let default_total: usize = defaults.iter().map(|(_, bytes)| *bytes).sum();
        if freed + default_total >= needed {
            for (key, bytes) in defaults {
                contexts.remove(&key);
                freed += bytes;
                dropped = true;
                if freed >= needed {
                    break;
                }
            }
        }
    }
    if contexts.is_empty() {
        if let Some(obj) = event.as_object_mut() {
            obj.remove("contexts");
        }
    }
    dropped
}

fn keep_last_frames(event: &mut Value) -> bool {
    let mut cut = false;
    each_frame_list(event, |frames| {
        if frames.len() > TRIMMED_FRAMES {
            frames.drain(..frames.len() - TRIMMED_FRAMES);
            cut = true;
        }
    });
    cut
}

/// Envelope bytes for one event payload: a header line, the item header line
/// with the payload's byte length, the payload and a newline.
pub(crate) fn event_envelope(
    payload: &[u8],
    event_id: &str,
    dsn: &str,
    sent_at: SystemTime,
) -> Vec<u8> {
    let header = json!({
        "event_id": event_id,
        "sent_at": format_timestamp(sent_at),
        "sdk": sdk_info(),
        "dsn": dsn,
    });
    let item = json!({
        "type": "event",
        "content_type": "application/json",
        "length": payload.len(),
    });
    let mut out = Vec::with_capacity(payload.len() + 512);
    out.extend_from_slice(header.to_string().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(item.to_string().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(payload);
    out.push(b'\n');
    out
}

/// How long to stop sending after a 429, at most 60 seconds.
///
/// `X-Sentry-Rate-Limits` wins over `Retry-After`; the first field of its
/// first entry is the delay in seconds. With neither, the maximum.
pub(crate) fn retry_after(rate_limits: Option<&str>, retry_after: Option<&str>) -> Duration {
    let seconds = |text: &str| text.trim().parse::<f64>().ok().filter(|s| s.is_finite());
    let delay = rate_limits
        .and_then(|limits| limits.split(',').next())
        .and_then(|entry| entry.split(':').next())
        .and_then(seconds)
        .or_else(|| retry_after.and_then(seconds))
        .unwrap_or(MAX_RETRY_AFTER);
    Duration::from_secs_f64(delay.clamp(0.0, MAX_RETRY_AFTER))
}

enum Item {
    /// An event and the stack of its newest exception. The worker turns the
    /// stack into frames and the event into bytes, off the caller's thread.
    Event {
        event_id: String,
        event: Value,
        stack: Option<Recorded>,
        /// What the event counts in [`MAX_QUEUE_BYTES`].
        size: usize,
        /// For the `before_send` hook.
        kind: EventKind,
    },
    /// Answer when every item queued before this one has been handled:
    /// `true` when no event was lost. With `report` the count of lost
    /// events starts again, otherwise the answer is always `true`.
    Flush {
        done: mpsc::Sender<bool>,
        report: bool,
    },
}

/// The caller's side of one client's event queue.
///
/// The worker thread starts with the first queued event and ends when the
/// last clone of the client is dropped and the queue is empty.
#[derive(Debug)]
pub(crate) struct Transport {
    configured: bool,
    credentials: Option<Credentials>,
    timeout: Duration,
    fallback: Arc<Fallback>,
    before_send: Option<BeforeSend>,
    queue: OnceLock<Option<SyncSender<Item>>>,
    dropped: Arc<AtomicU64>,
    /// Events that Monitor.io did not accept since the last [`Transport::flush`].
    lost: Arc<AtomicU64>,
    /// The bytes of the events in the queue, see [`MAX_QUEUE_BYTES`].
    queued_bytes: Arc<AtomicUsize>,
    reported_missing_key: AtomicBool,
    reported_invalid_key: AtomicBool,
}

impl Transport {
    /// `fallback` is the one that the client's pings use.
    pub(crate) fn new(config: &Config, fallback: Arc<Fallback>) -> Self {
        let ingest_key = config.ingest_key().unwrap_or_default();
        Self {
            configured: !ingest_key.trim().is_empty(),
            credentials: Credentials::new(ingest_key, config.ingest_url()),
            timeout: config.ingest_timeout(),
            fallback,
            before_send: config.before_send().cloned(),
            queue: OnceLock::new(),
            dropped: Arc::new(AtomicU64::new(0)),
            lost: Arc::new(AtomicU64::new(0)),
            queued_bytes: Arc::new(AtomicUsize::new(0)),
            reported_missing_key: AtomicBool::new(false),
            reported_invalid_key: AtomicBool::new(false),
        }
    }

    /// True when an ingest key is set, valid or not.
    pub(crate) fn configured(&self) -> bool {
        self.configured
    }

    /// True when credentials are valid, without logging.
    pub(crate) fn is_ready(&self) -> bool {
        self.credentials.is_some()
    }

    /// True when events can be sent. Says once why not.
    pub(crate) fn ready(&self) -> bool {
        if self.credentials.is_some() {
            return true;
        }
        if crate::capture::in_panic_hook() {
            return false;
        }
        if !self.configured {
            if !self.reported_missing_key.swap(true, Ordering::Relaxed) {
                log::error!(
                    "No ingest key detected. Set MONITORIO_INGEST_KEY (or CRONITOR_INGEST_KEY) or Config::with_ingest_key to capture errors and messages."
                );
            }
        } else if !self.reported_invalid_key.swap(true, Ordering::Relaxed) {
            log::error!(
                "Invalid ingest key or ingest URL. The ingest key (MONITORIO_INGEST_KEY / CRONITOR_INGEST_KEY) is the bare key of an Error App, not a URL or a DSN."
            );
        }
        false
    }

    /// Queue one event, with the stack of its newest exception if it has
    /// one. Returns false when it was not queued.
    pub(crate) fn submit_event(
        &self,
        event_id: &str,
        event: Value,
        stack: Option<Recorded>,
        kind: EventKind,
    ) -> bool {
        if !self.ready() {
            return false;
        }
        let Some(queue) = self.queue() else {
            return false;
        };
        let size = json_size(&event) + stack.as_ref().map_or(0, |_| STACK_BYTES);
        let before = self.queued_bytes.fetch_add(size, Ordering::Relaxed);
        if before > 0 && before + size > MAX_QUEUE_BYTES {
            self.queued_bytes.fetch_sub(size, Ordering::Relaxed);
            self.drop_newest();
            return false;
        }
        let item = Item::Event {
            event_id: event_id.to_string(),
            event,
            stack,
            size,
            kind,
        };
        match queue.try_send(item) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.queued_bytes.fetch_sub(size, Ordering::Relaxed);
                self.drop_newest();
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.queued_bytes.fetch_sub(size, Ordering::Relaxed);
                false
            }
        }
    }

    /// Count an event that did not fit the queue as lost; say so now and then.
    fn drop_newest(&self) {
        self.lost.fetch_add(1, Ordering::Relaxed);
        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if !crate::capture::in_panic_hook() && (dropped == 1 || dropped % 1000 == 0) {
            log::warn!("Monitor.io ingest queue is full, {dropped} event(s) dropped so far.");
        }
    }

    /// Wait up to `timeout` for the events queued so far to be sent. True
    /// when that happened in time and Monitor.io accepted every event queued
    /// since the last call.
    pub(crate) fn flush(&self, timeout: Duration) -> bool {
        self.wait(timeout, true)
    }

    /// Wait up to `timeout` for the events queued so far to be handled,
    /// accepted or not. What became of them is left for the next
    /// [`Transport::flush`] to tell.
    pub(crate) fn wait_until_handled(&self, timeout: Duration) {
        self.wait(timeout, false);
    }

    fn wait(&self, timeout: Duration, report: bool) -> bool {
        let Some(Some(queue)) = self.queue.get() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        let (done, wait) = mpsc::channel();
        let mut item = Item::Flush { done, report };
        loop {
            match queue.try_send(item) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    item = back;
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        wait.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(false)
    }

    fn queue(&self) -> Option<&SyncSender<Item>> {
        self.queue
            .get_or_init(|| {
                let credentials = self.credentials.clone()?;
                let (sender, receiver) = mpsc::sync_channel(MAX_QUEUE_SIZE);
                let counters = (
                    self.dropped.clone(),
                    self.lost.clone(),
                    self.queued_bytes.clone(),
                );
                let worker =
                    Worker::new(credentials, self.timeout, self.fallback.clone(), counters)
                        .with_before_send(self.before_send.clone());
                thread::Builder::new()
                    .name("monitorio-ingest".to_string())
                    .spawn(move || worker.run(receiver))
                    .map_err(|err| {
                        if !crate::capture::in_panic_hook() {
                            log::warn!("Monitor.io could not start its ingest thread: {err}");
                        }
                    })
                    .ok()?;
                Some(sender)
            })
            .as_ref()
    }
}

/// The sending side: owns the HTTP agent and what has been reported so far.
struct Worker {
    credentials: Credentials,
    timeout: Duration,
    fallback: Arc<Fallback>,
    agent: ureq::Agent,
    dropped: Arc<AtomicU64>,
    lost: Arc<AtomicU64>,
    queued_bytes: Arc<AtomicUsize>,
    before_send: Option<BeforeSend>,
    rate_limited_until: Option<Instant>,
    reported_rate_limit: bool,
    reported_rejected_key: bool,
    reported_send_failure: bool,
}

impl Worker {
    fn new(
        credentials: Credentials,
        timeout: Duration,
        fallback: Arc<Fallback>,
        (dropped, lost, queued_bytes): (Arc<AtomicU64>, Arc<AtomicU64>, Arc<AtomicUsize>),
    ) -> Self {
        Self {
            credentials,
            timeout,
            fallback,
            agent: ureq::AgentBuilder::new()
                .tls_connector(crate::tls::connector())
                .redirects(0)
                .build(),
            dropped,
            lost,
            queued_bytes,
            before_send: None,
            rate_limited_until: None,
            reported_rate_limit: false,
            reported_rejected_key: false,
            reported_send_failure: false,
        }
    }

    fn with_before_send(mut self, before_send: Option<BeforeSend>) -> Self {
        self.before_send = before_send;
        self
    }

    /// The event that the `before_send` hook returns, if there is a hook.
    /// `None` when the hook dropped the event; a hook that panics drops it
    /// too, and the event counts as lost.
    fn before_send(&self, event: Value, kind: EventKind) -> Option<Value> {
        let Some(hook) = &self.before_send else {
            return Some(event);
        };
        match hook.apply(event, &EventHint::new(kind)) {
            Ok(event) => event,
            Err(()) => {
                self.lost.fetch_add(1, Ordering::Relaxed);
                log::warn!("Monitor.io before_send panicked, the event was dropped.");
                None
            }
        }
    }

    fn run(mut self, queue: Receiver<Item>) {
        // what this thread logs is the SDK's own: the logging integrations skip it
        with_in_sdk(|| {
            for item in queue {
                match item {
                    Item::Event {
                        event_id,
                        event,
                        stack,
                        size,
                        kind,
                    } => {
                        self.queued_bytes.fetch_sub(size, Ordering::Relaxed);
                        // a panic that is caught here is not one for the panic hook
                        let accepted = crate::util::with_sdk_formatting(|| {
                            panic::catch_unwind(AssertUnwindSafe(|| {
                                let event = with_stack(event, stack);
                                // dropped by the hook: not sent, and not lost
                                let Some(event) = self.before_send(event, kind) else {
                                    return true;
                                };
                                let payload = event_bytes(event);
                                payload.is_some_and(|payload| self.deliver(&event_id, &payload))
                            }))
                        });
                        if accepted.is_err() {
                            log::warn!(
                                "Monitor.io could not send an envelope: the ingest thread panicked."
                            );
                        }
                        if !accepted.unwrap_or(false) {
                            self.lost.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Item::Flush { done, report } => {
                        let lost = match report {
                            true => self.lost.swap(0, Ordering::Relaxed),
                            false => 0,
                        };
                        let _ = done.send(lost == 0);
                    }
                }
            }
        });
    }

    /// Send one event, or drop it while rate limited. True when Monitor.io
    /// accepted it.
    fn deliver(&mut self, event_id: &str, payload: &[u8]) -> bool {
        if let Some(until) = self.rate_limited_until {
            let left = until.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                if !self.reported_rate_limit {
                    self.reported_rate_limit = true;
                    log::warn!(
                        "Monitor.io is rate limited for {:.0} more seconds; dropping events until then.",
                        left.as_secs_f64()
                    );
                }
                return false;
            }
        }
        let envelope = event_envelope(payload, event_id, &self.credentials.dsn, SystemTime::now());
        let Some(body) = gzip(&envelope) else {
            return false;
        };
        let result = self.fallback.walk(&self.credentials.hosts, |host| {
            self.agent
                .post(&format!("{host}/e"))
                .timeout(self.timeout)
                .set("Content-Type", "application/x-sentry-envelope")
                .set("Content-Encoding", "gzip")
                .set("User-Agent", user_agent())
                // In `Authorization`, not `X-Sentry-Auth`: the HTTP client hides
                // only `Authorization` and `Cookie` when it logs the request at
                // DEBUG, so the key would be in the application's log.
                .set("Authorization", &auth_header(&self.credentials.ingest_key))
                .send_bytes(&body)
                .map_err(Box::new)
        });
        let response = match result.map_err(|err| *err) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => {
                self.report_send_failure(format_args!(
                    "Monitor.io could not send an envelope: {}.",
                    describe_transport(&err)
                ));
                return false;
            }
        };
        match response.status() {
            200..=299 => {
                self.reported_send_failure = false;
                return true;
            }
            429 => {
                let delay = retry_after(
                    response.header("X-Sentry-Rate-Limits"),
                    response.header("Retry-After"),
                );
                self.rate_limited_until = Some(Instant::now() + delay);
                self.reported_rate_limit = false;
                log::warn!(
                    "Monitor.io rate limited the envelope (HTTP 429); not sending for {:.0} seconds.",
                    delay.as_secs_f64()
                );
            }
            status @ (401 | 403) => {
                if !self.reported_rejected_key {
                    self.reported_rejected_key = true;
                    log::error!(
                        "Monitor.io rejected the ingest key (HTTP {status}). Check MONITORIO_INGEST_KEY (or CRONITOR_INGEST_KEY) or Config::with_ingest_key."
                    );
                }
            }
            status => self.report_send_failure(format_args!(
                "Monitor.io rejected an envelope with HTTP {status}."
            )),
        }
        false
    }

    /// Log a failed send, unless one was logged since the last send that succeeded.
    fn report_send_failure(&mut self, message: std::fmt::Arguments<'_>) {
        if !self.reported_send_failure {
            self.reported_send_failure = true;
            log::warn!("{message} Further failures are not logged until a send succeeds.");
        }
    }
}

fn gzip(data: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn credentials_build_the_envelope_url_and_dsn() {
        let c = Credentials::new(KEY, "https://cronitor.link").unwrap();
        assert_eq!(
            c.hosts,
            [
                "https://ingest.monitor.io",
                "https://cronitor.link",
                "https://monitor.io"
            ]
        );
        assert_eq!(&*c.dsn, format!("https://{KEY}@cronitor.link/1"));

        let c = Credentials::new(KEY, "http://127.0.0.1:9000/proxy/x").unwrap();
        assert_eq!(c.hosts, ["http://127.0.0.1:9000/proxy/x"]);
        assert_eq!(&*c.dsn, format!("http://{KEY}@127.0.0.1:9000/proxy/x/1"));

        let c = Credentials::new(KEY, "https://[::1]:8443").unwrap();
        assert_eq!(c.hosts, ["https://[::1]:8443"]);
    }

    #[test]
    fn an_envelope_goes_on_to_the_host_that_answers() {
        let server = httpmock::MockServer::start();
        let envelopes = server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/e");
            then.status(200);
        });
        let mut credentials = Credentials::new(KEY, "https://ingest.monitor.io").unwrap();
        // nothing listens on ports 9 and 1; the connections are refused
        credentials.hosts = vec![
            "http://127.0.0.1:9".to_string(),
            "http://127.0.0.1:1".to_string(),
            server.base_url(),
        ];
        let mut worker = Worker::new(
            credentials,
            Duration::from_secs(5),
            Arc::default(),
            Default::default(),
        );
        assert!(worker.deliver("0123456789abcdef0123456789abcdef", b"{}"));
        envelopes.assert();
    }

    #[test]
    fn a_url_or_dsn_is_not_an_ingest_key() {
        for key in [
            "",
            "  ",
            "https://ingest.monitor.io/e",
            "https://0123456789abcdef0123456789abcdef@ingest.monitor.io/1",
            "abc@host",
        ] {
            assert_eq!(
                Credentials::new(key, "https://ingest.monitor.io"),
                None,
                "{key:?}"
            );
        }
        for url in [
            "ftp://ingest.monitor.io",
            "https://",
            "https://host:port",
            "ingest.monitor.io",
        ] {
            assert_eq!(Credentials::new(KEY, url), None, "{url:?}");
        }
    }

    #[test]
    fn timestamps_are_rfc3339_utc_with_microseconds() {
        let at = |secs: u64, micros: u32| UNIX_EPOCH + Duration::new(secs, micros * 1_000);
        assert_eq!(format_timestamp(at(0, 0)), "1970-01-01T00:00:00.000000Z");
        assert_eq!(
            format_timestamp(at(951_782_399, 1)),
            "2000-02-28T23:59:59.000001Z"
        );
        assert_eq!(
            format_timestamp(at(951_782_400, 0)),
            "2000-02-29T00:00:00.000000Z"
        );
        assert_eq!(
            format_timestamp(at(1_796_342_400, 123_456)),
            "2026-12-04T00:00:00.123456Z"
        );
    }

    #[test]
    fn envelope_has_three_lines_and_the_length_counts_bytes() {
        let payload = "{\"message\":\"h\u{e9}llo\"}".as_bytes();
        let bytes = event_envelope(payload, "ab", "https://k@h/1", UNIX_EPOCH);
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3], "");
        let header: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            header,
            json!({
                "event_id": "ab",
                "sent_at": "1970-01-01T00:00:00.000000Z",
                "sdk": {"name": "monitorio-rust", "version": SDK_VERSION},
                "dsn": "https://k@h/1",
            })
        );
        let item: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            item,
            json!({"type": "event", "content_type": "application/json", "length": payload.len()})
        );
        assert_eq!(lines[2].as_bytes(), payload);
    }

    fn frames(count: usize, context: usize) -> Value {
        let line = "x".repeat(context);
        Value::Array(
            (0..count)
                .map(|i| {
                    json!({
                        "function": format!("f{i}"),
                        "context_line": "boom()",
                        "pre_context": [line],
                        "post_context": [line],
                    })
                })
                .collect(),
        )
    }

    fn event(frame_count: usize, context: usize, extra: usize) -> Value {
        json!({
            "event_id": "ab",
            "extra": {"blob": "e".repeat(extra)},
            "exception": {"values": [
                {"type": "Cause", "value": "c"},
                {"type": "Error", "value": "v", "stacktrace": {"frames": frames(frame_count, context)}},
            ]},
        })
    }

    fn trimmed(event: Value) -> Value {
        let bytes = event_bytes(event).unwrap();
        assert!(bytes.len() <= MAX_EVENT_BYTES, "{} bytes", bytes.len());
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn a_small_event_is_sent_as_it_is() {
        let original = event(3, 10, 10);
        assert_eq!(trimmed(original.clone()), original);
    }

    /// Text that gzip cannot make much smaller.
    fn noise(length: usize) -> String {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut text = String::with_capacity(length);
        while text.len() < length {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // printable ASCII that JSON does not escape
            let letter = b'#' + (state >> 40) as u8 % 57;
            text.push(char::from(letter));
        }
        text
    }

    #[test]
    fn an_event_is_trimmed_to_what_the_server_stores_and_to_one_queue_message() {
        // under both limits: 195 KB of JSON that compresses to nearly nothing
        let original = event(3, 10, 195_000);
        assert_eq!(trimmed(original.clone()), original);

        // over 200 KB of JSON
        let out = trimmed(event(30, 5_000, 10));
        assert_eq!(out["extra"]["blob"], "e".repeat(10));
        assert_eq!(
            out["extra"]["_trimmed"],
            "source context dropped: event over 200 KB"
        );

        // under 200 KB of JSON but over 170 KiB compressed: more than one
        // queue message. JSON text compresses too well to get there, so the
        // check is shown on bytes that do not compress at all.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let incompressible: Vec<u8> = (0..199_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        assert!(incompressible.len() < MAX_EVENT_BYTES);
        assert_eq!(
            limit_exceeded(&incompressible),
            Some("event over 170 KB compressed")
        );

        // the text an earlier cut wrote is kept in front of the new note
        let mut noisy = event(3, 10, 10);
        noisy["extra"]["earlier"] = json!("kept");
        noisy["extra"]["_trimmed"] = json!("1 extra value cut to 1000 characters");
        let frames = &mut noisy["exception"]["values"][1]["stacktrace"]["frames"];
        frames[0]["pre_context"] = json!([noise(230 * 1024)]);
        let out = trimmed(noisy);
        assert_eq!(out["extra"]["earlier"], "kept");
        assert_eq!(
            out["extra"]["_trimmed"],
            "1 extra value cut to 1000 characters; source context dropped: event over 200 KB"
        );
        let bytes = serde_json::to_vec(&out).unwrap();
        assert!(gzip(&bytes).unwrap().len() <= MAX_COMPRESSED_BYTES);
    }

    #[test]
    fn an_oversized_event_loses_source_context_then_extra_then_frames() {
        let out = trimmed(event(30, 20_000, 10));
        let kept = &out["exception"]["values"][1]["stacktrace"]["frames"];
        assert_eq!(kept.as_array().unwrap().len(), 30);
        assert_eq!(kept[0]["context_line"], "boom()");
        assert!(kept[0].get("pre_context").is_none());
        assert_eq!(out["extra"]["blob"], "e".repeat(10));
        assert_eq!(
            out["extra"]["_trimmed"],
            "source context dropped: event over 200 KB"
        );

        let out = trimmed(event(30, 20_000, 3_000_000));
        assert_eq!(
            out["extra"],
            json!({"_trimmed": "source context dropped; extra dropped: event over 200 KB"})
        );

        let mut huge = event(100, 10, 10);
        for frame in huge["exception"]["values"][1]["stacktrace"]["frames"]
            .as_array_mut()
            .unwrap()
        {
            frame["function"] = Value::String("f".repeat(9_000));
        }
        let out = trimmed(huge);
        let kept = out["exception"]["values"][1]["stacktrace"]["frames"]
            .as_array()
            .unwrap();
        assert_eq!(kept.len(), 20);
        assert_eq!(
            out["extra"]["_trimmed"],
            "source context dropped; extra dropped; frames cut to the last 20 per exception: event over 200 KB"
        );
    }

    #[test]
    fn an_oversized_event_drops_oldest_breadcrumbs_and_contexts_before_frames() {
        let mut ev = event(30, 10, 10);
        let crumbs: Vec<Value> = (0..50)
            .map(|i| json!({"message": format!("{i}-{}", "b".repeat(25_000))}))
            .collect();
        ev["breadcrumbs"] = json!({"values": crumbs});
        ev["contexts"] = json!({"os": {"name": "linux"}});

        let out = trimmed(ev);
        let kept_crumbs = out["breadcrumbs"]["values"].as_array().unwrap();
        assert!(!kept_crumbs.is_empty() && kept_crumbs.len() < 50);
        assert!(kept_crumbs.last().unwrap()["message"]
            .as_str()
            .unwrap()
            .starts_with("49-"));
        assert!(out.get("contexts").is_some());
        assert_eq!(
            out["exception"]["values"][1]["stacktrace"]["frames"]
                .as_array()
                .unwrap()
                .len(),
            30
        );

        let mut big_ctx = event(30, 10, 10);
        big_ctx["contexts"] = json!({"huge": "c".repeat(1_200_000)});
        let out = trimmed(big_ctx);
        assert!(out.get("contexts").is_none());
        assert_eq!(
            out["exception"]["values"][1]["stacktrace"]["frames"]
                .as_array()
                .unwrap()
                .len(),
            30
        );

        let mut big_ctx_small_crumbs = event(5, 10, 10);
        big_ctx_small_crumbs["breadcrumbs"] =
            json!({"values": [{"message": "small-1"}, {"message": "small-2"}]});
        big_ctx_small_crumbs["contexts"] = json!({
            "os": {"name": "linux"},
            "device": {"arch": "x86_64"},
            "runtime": {"name": "rust"},
            "huge": "c".repeat(1_200_000),
        });
        let out = trimmed(big_ctx_small_crumbs);
        assert_eq!(out["breadcrumbs"]["values"].as_array().unwrap().len(), 2);
        assert!(out["contexts"].get("huge").is_none());
        assert_eq!(out["contexts"]["os"]["name"], "linux");
        assert_eq!(out["contexts"]["device"]["arch"], "x86_64");
        assert_eq!(out["contexts"]["runtime"]["name"], "rust");
    }

    #[test]
    fn retry_after_prefers_sentry_rate_limits_and_is_capped() {
        let secs = |limits, retry| retry_after(limits, retry).as_secs_f64();
        assert_eq!(secs(Some("7:error:org, 30::org"), Some("20")), 7.0);
        assert_eq!(secs(None, Some("20")), 20.0);
        assert_eq!(secs(Some("soon"), Some(" 2.5 ")), 2.5);
        assert_eq!(secs(None, Some("3600")), 60.0);
        assert_eq!(secs(None, Some("-5")), 0.0);
        assert_eq!(secs(None, Some("Wed, 21 Oct 2026 07:28:00 GMT")), 60.0);
        assert_eq!(secs(None, Some("nan")), 60.0);
        assert_eq!(secs(None, None), 60.0);
    }
}
