//! An application logger at `TRACE` sees every line of the SDK and of its
//! HTTP client. None of them may hold the ingest key.

mod common;

use std::sync::Mutex;
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config};

static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Everything;

impl log::Log for Everything {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // the listener's own lines show what it received
        if record.target().starts_with("httpmock") {
            return;
        }
        let line = format!("{} {} {}", record.level(), record.target(), record.args());
        RECORDS.lock().unwrap().push(line);
    }

    fn flush(&self) {}
}

#[test]
fn the_ingest_key_is_in_no_log_record_and_goes_in_the_authorization_header() {
    log::set_logger(&Everything).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    let key = "70000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    );
    client.capture_message("hello", CaptureOptions::new());
    assert!(client.flush(Duration::from_secs(5)));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 1);
    let headers = &envelopes[0].headers;
    assert!(headers["authorization"].starts_with(&format!("Sentry sentry_key={key}, ")));
    assert!(!headers.contains_key("x-sentry-auth"), "{headers:?}");

    let records = RECORDS.lock().unwrap();
    // the HTTP client did log the request, headers included
    assert!(
        records.iter().any(|line| line.contains("writing prelude")),
        "{records:?}"
    );
    let leaks: Vec<_> = records.iter().filter(|line| line.contains(key)).collect();
    assert!(leaks.is_empty(), "{leaks:?}");
}
