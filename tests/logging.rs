mod common;

use std::fmt;

use cronitor::{Client, Config};

const API_KEY: &str = "secret-api-key-4f1d";

struct PanickingDisplay;

impl fmt::Display for PanickingDisplay {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("this error cannot be printed")
    }
}

#[test]
fn failed_pings_are_logged_without_the_api_key_and_leave_the_result_alone() {
    let _logs = common::record_logs();
    // Nothing listens on this port; the connection is refused every time.
    let config = Config::new()
        .with_api_key(API_KEY)
        .with_ingest_url("http://127.0.0.1:9");
    let client = Client::new(config).with_retry_backoff(std::time::Duration::from_millis(1));

    let result: Result<u8, String> = client.job("dead-host", || Err("disk full".to_string()));
    assert_eq!(result.unwrap_err(), "disk full");

    let lines = common::logged();
    for line in &lines {
        assert!(!line.contains(API_KEY), "API key in a log line: {line}");
    }
    assert!(
        lines.iter().any(|l| l.contains("fail ping")),
        "the failed ping is reported: {lines:?}"
    );
}

#[test]
fn an_error_that_panics_when_printed_is_returned_unchanged() {
    let _logs = common::record_logs();
    let client = Client::new(Config::new());
    let result: Result<(), PanickingDisplay> = client.job("unprintable", || Err(PanickingDisplay));
    assert!(result.is_err());
}
