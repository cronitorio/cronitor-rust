//! In its own test binary: breadcrumbs and the panic hook are process-wide.
mod common;

use std::panic::{self, AssertUnwindSafe};
use std::thread;
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{add_breadcrumb, Breadcrumb, CaptureOptions, Client, Config};

/// What every Monitor.io SDK trims an event to: 200 KB of event JSON.
const MAX_EVENT_BYTES: usize = 200 * 1000;

/// Text that gzip cannot make much smaller.
fn noise(seed: u64, length: usize) -> String {
    let mut state = 0x2545_f491_4f6c_dd1d_u64 ^ seed;
    let mut text = String::with_capacity(length);
    while text.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        text.push(char::from(b'#' + (state >> 40) as u8 % 57));
    }
    text
}

#[derive(Debug)]
struct Failed;

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed with large breadcrumbs")
    }
}

impl std::error::Error for Failed {}

#[test]
fn every_kind_of_event_is_trimmed_to_200_kb_and_says_what_it_lost() {
    let key = "50000000000000000000000000000001";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_api_key("event-limits-api-key")
            .with_ingest_key(key)
            .with_ingest_url(server.base_url()),
    );

    // 100 breadcrumbs of 6 KB each that do not compress: about 600 KB
    for i in 0..100 {
        add_breadcrumb(Breadcrumb::new(format!("{i:03} {}", noise(i, 6000))));
    }

    client
        .capture_message("a message", CaptureOptions::new())
        .unwrap();
    client
        .capture_error(&Failed, CaptureOptions::new())
        .unwrap();
    let _: Result<(), String> = client.job("limits-job", || Err("job failed".to_string()));
    let panicked =
        thread::spawn(|| panic::catch_unwind(AssertUnwindSafe(|| panic!("panicked"))).is_err())
            .join()
            .unwrap();
    assert!(panicked);
    assert!(client.flush(Duration::from_secs(10)));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 4, "message, error, job, panic");
    for envelope in &envelopes {
        let event = &envelope.event;
        assert!(
            envelope.event_bytes <= MAX_EVENT_BYTES,
            "{} bytes: {}",
            envelope.event_bytes,
            event["exception"]["values"][0]["value"]
        );
        let crumbs = event["breadcrumbs"]["values"].as_array().unwrap();
        assert!(!crumbs.is_empty() && crumbs.len() < 100, "{}", crumbs.len());
        // the newest are kept
        assert!(crumbs.last().unwrap()["message"]
            .as_str()
            .unwrap()
            .starts_with("099 "));
        // an event with a stack loses its source lines first
        let note = event["extra"]["_trimmed"].as_str().unwrap();
        assert!(
            note == "breadcrumbs dropped: event over 200 KB"
                || note == "source context dropped; breadcrumbs dropped: event over 200 KB",
            "{note}"
        );
    }
}
