mod common;

use std::fmt;

use monitorio::{Client, Config};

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

mod transport {
    use std::time::Duration;

    use httpmock::prelude::*;
    use monitorio::{CaptureOptions, Client, Config};

    use super::common;

    const INGEST_KEY: &str = "feedfacefeedfacefeedfacefeedface";
    const FLUSH: Duration = Duration::from_secs(5);

    fn client(url: &str) -> Client {
        Client::new(
            Config::new()
                .with_ingest_key(INGEST_KEY)
                .with_ingest_url(url),
        )
    }

    fn lines_with(needle: &str) -> usize {
        common::logged()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    fn assert_no_ingest_key_logged() {
        for line in common::logged() {
            assert!(
                !line.contains(INGEST_KEY),
                "ingest key in a log line: {line}"
            );
        }
    }

    #[test]
    fn a_capture_without_an_ingest_key_sends_nothing_and_says_so_once() {
        let _logs = common::record_logs();
        let server = MockServer::start();
        let any = server.mock(|when, then| {
            when.any_request();
            then.status(200);
        });
        let config = Config::new()
            .with_api_key("an-api-key")
            .with_ingest_url(server.base_url());
        let client = Client::new(config);
        assert_eq!(client.capture_message("one", CaptureOptions::new()), None);
        assert_eq!(client.capture_message("two", CaptureOptions::new()), None);
        assert!(client.flush(FLUSH));
        assert_eq!(any.hits(), 0);
        assert_eq!(lines_with("No ingest key"), 1, "{:?}", common::logged());
    }

    #[test]
    fn a_dsn_as_the_ingest_key_sends_nothing_and_is_reported_once_without_its_value() {
        let _logs = common::record_logs();
        let dsn = format!("https://{INGEST_KEY}@ingest.monitor.io/1");
        let client = Client::new(Config::new().with_ingest_key(dsn));
        assert_eq!(client.capture_message("one", CaptureOptions::new()), None);
        assert_eq!(client.capture_message("two", CaptureOptions::new()), None);
        assert_eq!(
            lines_with("Invalid ingest key"),
            1,
            "{:?}",
            common::logged()
        );
        assert_no_ingest_key_logged();
    }

    #[test]
    fn a_rejected_ingest_key_is_reported_once_and_names_the_setting() {
        let _logs = common::record_logs();
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/e");
            then.status(403);
        });
        let client = client(&server.base_url());
        client
            .capture_message("one", CaptureOptions::new())
            .unwrap();
        client
            .capture_message("two", CaptureOptions::new())
            .unwrap();
        assert!(!client.flush(FLUSH));
        assert_eq!(
            lines_with("rejected the ingest key"),
            1,
            "{:?}",
            common::logged()
        );
        assert_eq!(lines_with("MONITORIO_INGEST_KEY"), 1);
        assert_eq!(lines_with("CRONITOR_INGEST_KEY"), 1);
        assert_no_ingest_key_logged();
    }

    #[test]
    fn a_failed_send_is_logged_once_until_a_send_succeeds() {
        let _logs = common::record_logs();
        let server = MockServer::start();
        let client = client(&server.base_url());
        let send = |status: u16, events: usize| {
            let mut mock = server.mock(|when, then| {
                when.method(POST).path("/e");
                then.status(status);
            });
            for _ in 0..events {
                client
                    .capture_message("event", CaptureOptions::new())
                    .unwrap();
            }
            assert_eq!(client.flush(FLUSH), status == 200);
            mock.assert_hits(events);
            mock.delete();
        };
        send(500, 3);
        assert_eq!(
            lines_with("not logged until a send succeeds"),
            1,
            "{:?}",
            common::logged()
        );
        send(200, 1);
        send(502, 2);
        assert_eq!(
            lines_with("not logged until a send succeeds"),
            2,
            "{:?}",
            common::logged()
        );
        assert_no_ingest_key_logged();
    }

    #[test]
    fn a_dead_host_is_logged_once_without_the_ingest_key() {
        let _logs = common::record_logs();
        let client = client("http://127.0.0.1:9");
        for _ in 0..3 {
            client
                .capture_message("event", CaptureOptions::new())
                .unwrap();
        }
        assert!(!client.flush(FLUSH));
        assert_eq!(
            lines_with("could not send an envelope"),
            1,
            "{:?}",
            common::logged()
        );
        assert_no_ingest_key_logged();
    }
}
