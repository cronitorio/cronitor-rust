//! In its own test binary: the panic hook and the log recorder are process-wide.
mod common;

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config, EventKind};
use serde_json::Value;

const FLUSH: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct Failed;

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed")
    }
}

impl std::error::Error for Failed {}

fn sink() -> MockServer {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    server
}

/// All in one test: the panic hook sends with the newest client.
#[test]
fn before_send_sees_every_event_once_can_change_or_drop_it_and_fails_closed() {
    let _logs = common::record_logs();

    // 1. Changes a field, sees each kind of event once, never a ping.
    let key = "80000000000000000000000000000001";
    let server = sink();
    let kinds = Arc::new(Mutex::new(Vec::new()));
    let seen = kinds.clone();
    let client = Client::new(
        Config::new()
            .with_api_key("before-send-api-key")
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
            .with_before_send(move |mut event, hint| {
                seen.lock().unwrap().push(hint.kind());
                if let Some(Value::Object(extra)) = event.get_mut("extra") {
                    extra.remove("customer_note");
                }
                event.insert("environment".into(), "from-hook".into());
                Some(event)
            }),
    );
    client
        .capture_error(&Failed, CaptureOptions::new().extra("customer_note", "n-1"))
        .unwrap();
    client
        .capture_message("hello", CaptureOptions::new().extra("keep", 1))
        .unwrap();
    let _: Result<(), String> = client.job("hook-job", || Err("job failed".into()));
    let caught = thread::spawn(|| panic::catch_unwind(|| panic!("hook panic")).is_err())
        .join()
        .unwrap();
    assert!(caught);
    assert!(client.flush(FLUSH));

    let events = common::events(key);
    assert_eq!(events.len(), 4);
    for event in &events {
        assert_eq!(event["environment"], "from-hook");
        assert!(event["extra"].get("customer_note").is_none());
        // the hook sees the finished event: the stack is in it
        if event.get("exception").is_some() {
            let values = event["exception"]["values"].as_array().unwrap();
            assert!(values.last().unwrap().get("stacktrace").is_some());
        }
    }
    assert_eq!(events[1]["extra"]["keep"], 1);
    let mut kinds = kinds.lock().unwrap().clone();
    kinds.sort_by_key(|kind| format!("{kind:?}"));
    assert_eq!(
        kinds,
        [
            EventKind::Error,
            EventKind::JobFailure,
            EventKind::Message,
            EventKind::Panic
        ]
    );

    // 2. Returning `None` drops the event.
    let key = "80000000000000000000000000000002";
    let server = sink();
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
            .with_before_send(|event, _| {
                let drop = event["message"]["formatted"] == "drop me";
                (!drop).then_some(event)
            }),
    );
    client.capture_message("drop me", CaptureOptions::new());
    client.capture_message("keep me", CaptureOptions::new());
    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["message"]["formatted"], "keep me");

    // 3. A hook that panics drops the event, says so once, and the
    //    application goes on.
    let key = "80000000000000000000000000000003";
    let server = sink();
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
            .with_before_send(|event, _| {
                CALLS.fetch_add(1, Ordering::SeqCst);
                if event["message"]["formatted"] == "hook fails" {
                    panic!("before_send bug");
                }
                Some(event)
            }),
    );
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        client.capture_message("hook fails", CaptureOptions::new());
        client.flush(FLUSH)
    }));
    assert!(result.is_ok(), "the hook's panic reached the application");
    // the event of the failed hook counts as not delivered
    assert_eq!(result.ok(), Some(false));
    client.capture_message("after", CaptureOptions::new());
    assert!(client.flush(FLUSH));
    assert_eq!(CALLS.load(Ordering::SeqCst), 2);
    let events = common::events(key);
    assert_eq!(events.len(), 1, "the event of the failed hook was dropped");
    assert_eq!(events[0]["message"]["formatted"], "after");
    let warnings: Vec<String> = common::logged()
        .into_iter()
        .filter(|line| line.contains("before_send"))
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("WARN"), "{warnings:?}");
}
