//! The only test of this binary, so that its capture is the first one of
//! the process: the first time a process resolves a stack it has to read
//! its own debug information, which takes a hundred milliseconds or more.

mod common;

use std::time::{Duration, Instant};

use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config};

#[derive(Debug)]
struct ImportFailed;

impl std::fmt::Display for ImportFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("import failed")
    }
}

impl std::error::Error for ImportFailed {}

#[test]
fn the_first_capture_does_not_resolve_its_stack_on_the_calling_thread() {
    let key = "30000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let config = Config::new()
        .with_ingest_key(key)
        .with_ingest_url(server.base_url());
    let client = Client::new(config);

    let started = Instant::now();
    let event_id = client.capture_error(&ImportFailed, CaptureOptions::new());
    let blocked = started.elapsed();
    assert!(event_id.is_some());
    assert!(client.flush(Duration::from_secs(30)));

    // the stack was resolved all the same, by the thread that sends the event
    let event = &common::events(key)[0];
    let frames = event["exception"]["values"][0]["stacktrace"]["frames"]
        .as_array()
        .expect("the event has a stack");
    assert!(
        frames.iter().any(|frame| frame["in_app"] == true),
        "{frames:?}"
    );
    // 130 to 440 ms when the caller resolved the stack; well under 1 ms now.
    // The limit leaves room for a busy machine.
    assert!(
        blocked < Duration::from_millis(60),
        "capture_error blocked its caller for {blocked:?}"
    );
}
