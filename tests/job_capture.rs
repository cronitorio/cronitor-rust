mod common;

use std::collections::HashMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use common::Build;
use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config, JobOptions};
use serde_json::{json, Value};

const API_KEY: &str = "job-api-key";

type Ping = (HashMap<String, String>, Instant);

static PINGS: Mutex<Vec<(String, Ping)>> = Mutex::new(Vec::new());

fn record_ping(req: &HttpMockRequest) -> bool {
    let key = req.path.rsplit('/').next().unwrap_or_default().to_string();
    let params = req
        .query_params
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    PINGS.lock().unwrap().push((key, (params, Instant::now())));
    true
}

fn pings_for(key: &str) -> Vec<Ping> {
    let pings = PINGS.lock().unwrap();
    pings
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, p)| p.clone())
        .collect()
}

/// A collector for pings and envelopes on one host, and a client that sends
/// both to it.
fn collector(ingest_key: &str) -> (MockServer, Client) {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET)
            .path_contains(format!("/p/{API_KEY}/"))
            .matches(record_ping);
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    let config = Config::new()
        .with_api_key(API_KEY)
        .with_ingest_key(ingest_key)
        .with_ingest_url(server.base_url())
        .with_panic_hook(false);
    (server, Client::new(config))
}

fn functions(exception: &Value) -> Vec<String> {
    exception["stacktrace"]["frames"]
        .as_array()
        .map(|frames| {
            frames
                .iter()
                .map(|f| f["function"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_failing_job_sends_the_fail_ping_then_one_unhandled_event_with_the_same_series() {
    let key = "10000000000000000000000000000001";
    let (_server, client) = collector(key);

    let options = JobOptions::new("failing-job").env("staging");
    let result: Result<(), String> = client.job_with(options, || Err("disk full".to_string()));
    assert_eq!(result.unwrap_err(), "disk full");

    let pings = pings_for("failing-job");
    assert_eq!(pings.len(), 2, "{pings:?}");
    let (run, (fail, fail_at)) = (&pings[0].0, &pings[1]);
    assert_eq!(run["state"], "run");
    assert_eq!(fail["state"], "fail");
    assert_eq!(fail["message"], "disk full");

    // the wrapper waited for the event: no flush is needed
    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 1);
    assert!(
        *fail_at <= envelopes[0].received,
        "the fail ping is sent first"
    );
    let event = &envelopes[0].event;
    assert_eq!(event["level"], "error");
    assert_eq!(event["environment"], "staging");
    assert_eq!(
        event["tags"],
        json!({"cronitor.monitor": "failing-job", "cronitor.series": run["series"]})
    );
    let values = event["exception"]["values"].as_array().unwrap();
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["type"], "String");
    assert_eq!(values[0]["module"], "alloc::string");
    assert_eq!(values[0]["value"], "disk full");
    assert_eq!(
        values[0]["mechanism"],
        json!({"type": "cronitor.job", "handled": false})
    );
    let functions = functions(&values[0]);
    assert!(
        functions
            .last()
            .unwrap()
            .contains("a_failing_job_sends_the_fail_ping"),
        "the newest frame is the job's caller: {functions:?}"
    );
    assert!(!functions
        .iter()
        .any(|f| f.starts_with("monitorio::") || f.starts_with("<monitorio::")));
}

#[test]
fn a_panicking_job_sends_the_stack_of_the_panic_and_resumes_it() {
    let key = "10000000000000000000000000000002";
    let (_server, client) = collector(key);

    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        client.job::<(), String, _>("panicking-job", || panic!("kaboom"))
    }));
    let payload = outcome.expect_err("the panic is resumed");
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"kaboom"));

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let values = events[0]["exception"]["values"].as_array().unwrap();
    assert_eq!(values.len(), 1);
    assert_eq!(events[0]["level"], "fatal");
    assert_eq!(values[0]["type"], "panic");
    assert_eq!(values[0]["value"], "kaboom");
    assert_eq!(
        values[0]["mechanism"],
        json!({"type": "cronitor.job", "handled": false})
    );
    assert_eq!(events[0]["tags"]["cronitor.monitor"], "panicking-job");

    let frames = values[0]["stacktrace"]["frames"].as_array().unwrap();
    let functions = functions(&values[0]);
    let panicked = frames
        .iter()
        .rfind(|f| f["in_app"] == true)
        .expect("an application frame");
    let function = panicked["function"].as_str().unwrap();
    let test = "a_panicking_job_sends_the_stack_of_the_panic";
    let build = common::build();
    assert!(
        match build {
            Build::Debug => function.contains(test) && function.contains("closure"),
            // a function of such a build has a name without a path
            Build::Lines => function == "{closure}",
            // the job closure and the test are folded into one function
            Build::Bare => function.contains(test),
        },
        "the newest application frame is the job closure: {functions:?}"
    );
    if build == Build::Bare {
        assert!(panicked.get("filename").is_none(), "{panicked}");
        assert!(panicked.get("context_line").is_none(), "{panicked}");
    } else {
        assert_eq!(panicked["filename"], "tests/job_capture.rs");
        assert!(
            panicked["context_line"]
                .as_str()
                .unwrap()
                .contains("panic!(\"kaboom\")"),
            "{panicked}"
        );
    }
    for hidden in [
        "monitorio::",
        "core::panicking::",
        "rust_begin_unwind",
        "panic_with_hook",
    ] {
        assert!(
            !functions
                .iter()
                .any(|f| f.starts_with(hidden) || f.ends_with(hidden)),
            "{hidden} in {functions:?}"
        );
    }
}

/// Prints its causes in the alternate form, as `anyhow::Error` does.
#[derive(Debug)]
struct WithCauses;

impl std::error::Error for WithCauses {}

impl std::fmt::Display for WithCauses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nightly import")?;
        if f.alternate() {
            f.write_str(": read orders.csv: No such file or directory")?;
        }
        Ok(())
    }
}

/// Its `Display` is a `Debug` form, which the alternate form spreads over lines.
struct Structured {
    code: u32,
}

impl std::fmt::Display for Structured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Structured")
            .field("code", &self.code)
            .finish()
    }
}

#[test]
fn a_failed_job_sends_the_causes_that_the_error_prints_in_its_alternate_form() {
    let key = "1000000000000000000000000000000b";
    let (_server, client) = collector(key);

    let failed: Result<(), WithCauses> = client.job("job-error-chain", || Err(WithCauses));
    assert!(failed.is_err());
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let exception = &events[0]["exception"]["values"][0];
    assert_eq!(
        exception["value"],
        "nightly import: read orders.csv: No such file or directory"
    );
    assert_eq!(exception["type"], "WithCauses");
    // the fail ping keeps the short text
    let fail = &pings_for("job-error-chain")[1].0;
    assert_eq!(fail["state"], "fail");
    assert_eq!(fail["message"], "nightly import");

    // an error that the job captured itself is still not sent again
    let failed: Result<(), WithCauses> = client.job("job-error-chain", || {
        client.capture_error(&WithCauses, CaptureOptions::new());
        Err(WithCauses)
    });
    assert!(failed.is_err());
    assert!(client.flush(Duration::from_secs(5)));
    assert_eq!(common::events(key).len(), 2);

    // an alternate form that is something else than more causes is not used
    let failed: Result<(), Structured> =
        client.job("job-error-chain", || Err(Structured { code: 7 }));
    assert!(failed.is_err());
    let events = common::events(key);
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[2]["exception"]["values"][0]["value"],
        "Structured { code: 7 }"
    );
}

#[inline(never)]
fn caught_inside_the_job() {
    panic!("a panic the job recovers from");
}

#[test]
fn a_panic_raised_again_does_not_get_the_stack_of_an_earlier_caught_panic() {
    let key = "1000000000000000000000000000000a";
    let (_server, client) = collector(key);

    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        client.job::<(), String, _>("stale-panic-stack", || {
            let caught = panic::catch_unwind(caught_inside_the_job);
            assert!(caught.is_err());
            // what a caller of `thread::join` or of a task's `JoinError` does
            // with the panic of a worker: no panic hook runs for it
            panic::resume_unwind(Box::new("worker failed: disk full".to_string()))
        })
    }));
    assert!(outcome.is_err());

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let exception = &events[0]["exception"]["values"][0];
    assert_eq!(exception["value"], "worker failed: disk full");
    let functions = functions(exception);
    assert!(
        !functions
            .iter()
            .any(|f| f.contains("caught_inside_the_job")),
        "the stack is the one of another panic: {functions:?}"
    );
    assert!(
        functions
            .iter()
            .any(|f| f.contains("a_panic_raised_again_does_not_get_the_stack")),
        "the stack is the one of the job: {functions:?}"
    );
}

#[test]
fn an_error_captured_inside_the_job_is_not_sent_again_by_the_wrapper() {
    let key = "10000000000000000000000000000003";
    let (_server, client) = collector(key);

    let result: Result<(), std::num::ParseIntError> = client.job("captured-inside", || {
        let error = "x".parse::<u32>().unwrap_err();
        client.capture_error(&error, CaptureOptions::new()).unwrap();
        Err(error)
    });
    assert!(result.is_err());
    assert!(client.flush(Duration::from_secs(5)));

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let pings = pings_for("captured-inside");
    assert_eq!(
        events[0]["exception"]["values"][0]["mechanism"]["handled"],
        true
    );
    assert_eq!(
        events[0]["tags"],
        json!({"cronitor.monitor": "captured-inside", "cronitor.series": pings[0].0["series"]})
    );
}

#[test]
fn an_error_crossing_two_jobs_is_sent_once_for_the_inner_job() {
    let key = "10000000000000000000000000000004";
    let (_server, client) = collector(key);

    let result: Result<(), String> = client.job("outer-job", || {
        client.job("inner-job", || Err::<(), _>("inner failed".to_string()))
    });
    assert_eq!(result.unwrap_err(), "inner failed");

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["tags"]["cronitor.monitor"], "inner-job");
    assert_eq!(pings_for("outer-job")[1].0["state"], "fail");
}

#[test]
fn a_failing_job_without_an_ingest_key_sends_only_its_pings_and_logs_nothing() {
    let _logs = common::record_logs();
    let server = MockServer::start();
    let pings = server.mock(|when, then| {
        when.method(GET).path(format!("/p/{API_KEY}/no-ingest-key"));
        then.status(200);
    });
    let other = server.mock(|when, then| {
        when.method(POST);
        then.status(200);
    });
    let config = Config::new()
        .with_api_key(API_KEY)
        .with_ingest_url(server.base_url())
        .with_panic_hook(false);
    let client = Client::new(config);

    let result: Result<(), String> = client.job("no-ingest-key", || Err("failed".to_string()));
    assert_eq!(result.unwrap_err(), "failed");
    assert!(client.flush(Duration::from_secs(1)));

    assert_eq!(pings.hits(), 2);
    assert_eq!(other.hits(), 0);
    let lines = common::logged();
    assert!(!lines.iter().any(|l| l.contains("ingest key")), "{lines:?}");
}

#[test]
fn capture_exceptions_can_be_turned_off_for_the_client_or_for_one_job() {
    let key = "10000000000000000000000000000005";
    let (_server, client) = collector(key);
    let fail = || Err::<(), String>("failed".to_string());

    let _ = client.job_with(
        JobOptions::new("capture-off").capture_exceptions(false),
        fail,
    );
    assert!(client.flush(Duration::from_secs(5)));
    assert_eq!(common::events(key).len(), 0);

    let config = client.config().clone().with_capture_exceptions(false);
    let quiet = Client::new(config);
    let _ = quiet.job("capture-off-by-config", fail);
    assert!(quiet.flush(Duration::from_secs(5)));
    assert_eq!(common::events(key).len(), 0);

    let _ = quiet.job_with(JobOptions::new("capture-on").capture_exceptions(true), fail);
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["tags"]["cronitor.monitor"], "capture-on");
}

#[test]
fn captures_inside_a_job_are_bound_to_its_run_on_the_same_thread_only() {
    let key = "10000000000000000000000000000006";
    let (_server, client) = collector(key);

    let result: Result<u8, String> = client.job("bound-job", || {
        client.capture_message("inside", CaptureOptions::new());
        client.capture_message("elsewhere", CaptureOptions::new().monitor("other-monitor"));
        std::thread::scope(|scope| {
            scope.spawn(|| client.capture_message("worker thread", CaptureOptions::new()));
        });
        Ok(1)
    });
    assert_eq!(result.unwrap(), 1);
    client.capture_message("after", CaptureOptions::new());
    assert!(client.flush(Duration::from_secs(5)));

    let series = pings_for("bound-job")[0].0["series"].clone();
    let tags: HashMap<String, Value> = common::events(key)
        .into_iter()
        .map(|e| {
            (
                e["message"]["formatted"].as_str().unwrap().to_string(),
                e["tags"].clone(),
            )
        })
        .collect();
    assert_eq!(
        tags.len(),
        4,
        "a job that succeeds sends no event of its own"
    );
    assert_eq!(
        tags["inside"],
        json!({"cronitor.monitor": "bound-job", "cronitor.series": series})
    );
    assert_eq!(
        tags["elsewhere"],
        json!({"cronitor.monitor": "other-monitor"})
    );
    assert_eq!(tags["worker thread"], json!({}));
    assert_eq!(tags["after"], json!({}));
}

#[test]
fn flush_after_a_job_tells_that_the_event_of_the_job_was_not_accepted() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    let refused = server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(500);
    });
    let config = Config::new()
        .with_api_key(API_KEY)
        .with_ingest_key("1000000000000000000000000000000c")
        .with_ingest_url(server.base_url())
        // or this client would send the panics of the other tests here
        .with_panic_hook(false);
    let client = Client::new(config);

    let result: Result<(), String> = client.job("refused-event", || Err("failed".to_string()));
    assert!(result.is_err());
    // the wrapper has waited for the event: its wait does not use up the answer
    assert_eq!(refused.hits(), 1);
    assert!(!client.flush(Duration::from_secs(5)));
}

#[test]
fn the_wrapper_waits_at_most_two_seconds_for_its_event_and_returns_the_job_error() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(200).delay(Duration::from_secs(10));
    });
    let config = Config::new()
        .with_api_key(API_KEY)
        .with_ingest_key("10000000000000000000000000000007")
        .with_ingest_url(server.base_url())
        .with_ingest_timeout(Duration::from_secs(30))
        .with_panic_hook(false);
    let client = Client::new(config);

    let started = Instant::now();
    let result: Result<(), String> = client.job("slow-ingest", || Err("failed".to_string()));
    let elapsed = started.elapsed();
    assert_eq!(result.unwrap_err(), "failed");
    assert!(elapsed >= Duration::from_millis(1900), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(3500), "{elapsed:?}");
}

#[test]
fn a_dead_ingest_host_leaves_the_job_result_alone() {
    let config = Config::new()
        .with_api_key(API_KEY)
        .with_ingest_key("10000000000000000000000000000008")
        .with_ingest_url("http://127.0.0.1:9")
        .with_panic_hook(false);
    let client = Client::new(config).with_retry_backoff(Duration::from_millis(1));

    let started = Instant::now();
    let result: Result<(), String> = client.job("dead-host", || Err("failed".to_string()));
    assert_eq!(result.unwrap_err(), "failed");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let ok: Result<u8, String> = client.job("dead-host", || Ok(3));
    assert_eq!(ok.unwrap(), 3);
}

#[test]
fn jobs_panicking_on_two_threads_each_send_their_own_stack() {
    let key = "10000000000000000000000000000009";
    let (_server, client) = collector(key);

    fn first_job() -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(50));
        panic!("first job panicked")
    }
    fn second_job() -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(50));
        panic!("second job panicked")
    }
    std::thread::scope(|scope| {
        let first = scope.spawn(|| client.job("first-job", first_job));
        let second = scope.spawn(|| client.job("second-job", second_job));
        assert!(first.join().is_err());
        assert!(second.join().is_err());
    });

    let events = common::events(key);
    assert_eq!(events.len(), 2);
    for (monitor, function) in [("first-job", "first_job"), ("second-job", "second_job")] {
        let event = events
            .iter()
            .find(|e| e["tags"]["cronitor.monitor"] == monitor)
            .unwrap();
        let exception = &event["exception"]["values"][0];
        assert_eq!(
            exception["value"],
            format!("{} panicked", monitor.replace('-', " "))
        );
        let functions = functions(exception);
        assert!(
            functions.iter().any(|f| f.ends_with(function)),
            "{functions:?}"
        );
    }
}

#[test]
fn ping_messages_built_from_errors_panics_and_return_values_hold_no_credentials() {
    let (_server, client) = collector("1000000000000000000000000000000f");

    let _: Result<(), String> = client.job("scrub-err", || {
        Err("charge failed: token=tok-secret-1 for https://u:pw-secret-2@db".to_string())
    });
    let panicked = panic::catch_unwind(AssertUnwindSafe(|| {
        client.job::<(), String, _>("scrub-panic", || panic!("lost Bearer b-secret-3"))
    }));
    assert!(panicked.is_err());
    let _: Result<String, String> = client.job("scrub-ok", || {
        Ok("logged in with password=pw-secret-4".to_string())
    });
    client
        .monitor("scrub-own")
        .ping(
            monitorio::PingOptions::new()
                .message("rotated api_key=k-secret-5 for ada@example.test"),
        )
        .unwrap();

    let message = |key: &str, state: &str| -> String {
        pings_for(key)
            .into_iter()
            .find(|(params, _)| params.get("state").map(String::as_str) == Some(state))
            .and_then(|(params, _)| params.get("message").cloned())
            .unwrap_or_default()
    };
    assert_eq!(
        message("scrub-err", "fail"),
        "charge failed: token=[Filtered] for https://[Filtered]@db"
    );
    assert_eq!(message("scrub-panic", "fail"), "lost Bearer [Filtered]");
    assert_eq!(
        message("scrub-ok", "complete"),
        "\"logged in with password=[Filtered]\""
    );
    // the scrubber looks for credentials, not for personal data
    let own = pings_for("scrub-own")
        .into_iter()
        .find_map(|(params, _)| params.get("message").cloned())
        .unwrap_or_default();
    assert_eq!(own, "rotated api_key=[Filtered] for ada@example.test");
}
