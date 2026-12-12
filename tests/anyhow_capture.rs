#![cfg(feature = "anyhow")]

mod common;

use std::time::Duration;

use anyhow::Context;
use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config};

const FLUSH: Duration = Duration::from_secs(5);

#[inline(never)]
fn create_origin_error() -> anyhow::Result<()> {
    let input = std::hint::black_box("not-a-number");
    let res: anyhow::Result<u32> = input.parse().context("failed reading config");
    let res = std::hint::black_box(res);
    res.map(|_| ())
}

#[inline(never)]
fn report_error(client: &Client, err: &anyhow::Error) -> Option<String> {
    std::hint::black_box(client.capture_anyhow(err, CaptureOptions::new()))
}

#[test]
fn capture_anyhow_uses_error_backtrace_and_chain() {
    std::env::set_var("RUST_LIB_BACKTRACE", "1");

    let key = "40000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url()),
    );

    let err = create_origin_error().unwrap_err();
    assert_eq!(
        err.backtrace().status(),
        std::backtrace::BacktraceStatus::Captured,
        "test requires anyhow backtrace capture"
    );

    report_error(&client, &err).unwrap();
    client
        .monitor("anyhow-job")
        .with_env("staging")
        .capture_anyhow(&err, CaptureOptions::new())
        .unwrap();
    assert!(client.flush(FLUSH));

    let events = common::events(key);
    assert_eq!(events.len(), 2);

    let event = &events[0];
    let values = event["exception"]["values"].as_array().unwrap();
    assert_eq!(values.len(), 2, "{values:?}");
    assert_eq!(values[0]["type"], "ParseIntError");
    assert_eq!(values[0]["value"], "invalid digit found in string");
    assert!(values[0].get("stacktrace").is_none());

    assert_eq!(values[1]["type"], "Error");
    assert_eq!(values[1]["value"], "failed reading config");

    let frames = values[1]["stacktrace"]["frames"].as_array().unwrap();
    let functions: Vec<&str> = frames
        .iter()
        .map(|f| f["function"].as_str().unwrap())
        .collect();
    let top_in_app = frames
        .iter()
        .rfind(|f| f["in_app"] == true)
        .expect("an in_app frame");
    assert!(
        top_in_app["function"]
            .as_str()
            .unwrap()
            .contains("create_origin_error"),
        "expected origin function on top, got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.contains("report_error")),
        "should use error creation backtrace, not capture call stack: {functions:?}"
    );
    let newest = functions.last().unwrap();
    assert!(
        !newest.contains("anyhow::")
            && !newest.starts_with("std::backtrace::")
            && !newest.contains("core::ops::try_trait::"),
        "machinery frame leaked on top: {functions:?}"
    );

    let monitor_event = &events[1];
    assert_eq!(monitor_event["tags"]["cronitor.monitor"], "anyhow-job");
    assert_eq!(monitor_event["environment"], "staging");

    // Display-only context errors (e.g. Option::context) get type "Error" rather than the first message word.
    let missing: anyhow::Error = None::<u8>.context("value was missing").unwrap_err();
    client
        .capture_anyhow(&missing, CaptureOptions::new())
        .unwrap();
    assert!(client.flush(FLUSH));
    let events = common::events(key);
    let exc = &events[2]["exception"]["values"][0];
    assert_eq!(exc["type"], "Error");
    assert_eq!(exc["value"], "value was missing");
}
