mod common;

use std::time::{Duration, Instant};

use common::Build;
use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config, Level};
use serde_json::{json, Value};

const FLUSH: Duration = Duration::from_secs(5);

fn client_for(server: &MockServer, ingest_key: &str) -> Client {
    Client::new(
        Config::new()
            .with_ingest_key(ingest_key)
            .with_ingest_url(server.base_url()),
    )
}

fn is_hex32(value: &Value) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[test]
fn capture_message_posts_a_gzipped_envelope_with_the_sentry_headers() {
    let key = "00000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let event_id = client
        .capture_message("Disk 90% full", CaptureOptions::new())
        .expect("the event is queued");
    assert!(client.flush(FLUSH));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 1);
    let envelope = &envelopes[0];
    assert_eq!(
        envelope.headers["content-type"],
        "application/x-sentry-envelope"
    );
    assert_eq!(envelope.headers["content-encoding"], "gzip");
    assert_eq!(envelope.headers["user-agent"], monitorio::user_agent());
    assert_eq!(
        envelope.headers["authorization"],
        format!(
            "Sentry sentry_key={key}, sentry_version=7, sentry_client=monitorio-rust/{}",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(!envelope.headers.contains_key("x-sentry-auth"));
    let sdk = json!({"name": "monitorio-rust", "version": env!("CARGO_PKG_VERSION")});
    assert_eq!(envelope.header["event_id"], event_id.as_str());
    assert_eq!(envelope.header["sdk"], sdk);
    assert_eq!(
        envelope.header["dsn"],
        format!("http://{key}@{}/1", server.address())
    );
    assert_eq!(envelope.item["type"], "event");
    assert_eq!(envelope.item["content_type"], "application/json");

    let event = &envelope.event;
    assert!(is_hex32(&event["event_id"]), "{event}");
    assert_eq!(event["event_id"], event_id.as_str());
    let timestamp = event["timestamp"].as_str().unwrap();
    assert_eq!(
        timestamp.len(),
        "2026-12-04T00:00:00.000000Z".len(),
        "{timestamp}"
    );
    assert!(timestamp.ends_with('Z'));
    assert_eq!(event["platform"], "native");
    assert_eq!(event["level"], "info");
    assert_eq!(
        event["server_name"],
        hostname::get().unwrap().to_string_lossy().as_ref()
    );
    assert_eq!(event["message"], json!({"formatted": "Disk 90% full"}));
    assert_eq!(event["sdk"], sdk);
    assert_eq!(event["tags"], json!({}));
    assert_eq!(event["extra"], json!({}));
    for absent in ["release", "environment", "fingerprint", "exception"] {
        assert!(event.get(absent).is_none(), "{absent} in {event}");
    }
}

#[test]
fn capture_options_set_level_tags_extra_fingerprint_and_the_monitor_binding() {
    let key = "00000000000000000000000000000002";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/proxy/e", 200);
    let config = Config::new()
        .with_ingest_key(key)
        .with_ingest_url(server.url("/proxy/"))
        .with_environment("production")
        .with_release("2.4.1");
    let client = Client::new(config);

    let options = CaptureOptions::new()
        .monitor("import-orders")
        .series("run-7")
        .level(Level::Warning)
        .tag("region", "us-east-1")
        .extra("batch", 42)
        .extra("ratio", f64::NAN)
        .extra("mount", json!({"path": "/var"}))
        .fingerprint(["disk-space", "warning"]);
    client.capture_message("Disk 90% full", options).unwrap();
    assert!(client.flush(FLUSH));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes[0].path, "/proxy/e");
    let event = &envelopes[0].event;
    assert_eq!(event["level"], "warning");
    assert_eq!(
        event["tags"],
        json!({"cronitor.monitor": "import-orders", "cronitor.series": "run-7", "region": "us-east-1"})
    );
    assert_eq!(
        event["extra"],
        json!({"batch": 42, "ratio": null, "mount": {"path": "/var"}})
    );
    assert_eq!(event["fingerprint"], json!(["disk-space", "warning"]));
    assert_eq!(event["release"], "2.4.1");
    assert_eq!(event["environment"], "production");
}

#[test]
fn monitor_captures_are_bound_to_its_key_and_environment() {
    let key = "00000000000000000000000000000003";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);
    let monitor = client.monitor("nightly-backup").with_env("staging");

    monitor
        .capture_message("Backup finished with warnings", CaptureOptions::new())
        .unwrap();
    assert!(client.flush(FLUSH));

    let event = &common::events(key)[0];
    assert_eq!(event["tags"], json!({"cronitor.monitor": "nightly-backup"}));
    assert_eq!(event["environment"], "staging");
}

#[test]
fn huge_and_hostile_values_are_capped_and_the_event_stays_under_one_megabyte() {
    let key = "00000000000000000000000000000004";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let big = "\u{1F980}".repeat(750_000);
    assert_eq!(big.len(), 3_000_000);
    let config = Config::new()
        .with_ingest_key(key)
        .with_ingest_url(server.base_url())
        .with_environment(big.clone())
        .with_release(big.clone());
    let client = Client::new(config);

    let mut nested = json!("leaf");
    for _ in 0..200 {
        nested = json!([nested]);
    }
    let mut options = CaptureOptions::new()
        .monitor("capped")
        .series(&big)
        .extra("nested", nested)
        // ASCII here: 32 parts of 1024 four-byte characters alone would be
        // 131 KB, and with the tags the event would lose `extra` to the
        // 200 KB limit before this test could look at it
        .fingerprint((0..40).map(|_| "f".repeat(3_000_000)));
    for i in 0..60 {
        options = options.tag(format!("{i}-{big}"), &big);
    }
    client.capture_message(&big, options.clone()).unwrap();
    client
        .capture_message("small", options.extra("blob", big.clone()))
        .unwrap();
    assert!(client.flush(FLUSH));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 2);
    for envelope in &envelopes {
        assert!(
            envelope.event_bytes < 1_000_000,
            "{} bytes",
            envelope.event_bytes
        );
    }
    let chars = |value: &Value| value.as_str().unwrap().chars().count();
    let event = &envelopes[0].event;
    assert_eq!(chars(&event["message"]["formatted"]), 4000);
    assert_eq!(chars(&event["release"]), 255);
    assert_eq!(chars(&event["environment"]), 255);
    let tags = event["tags"].as_object().unwrap();
    assert_eq!(tags.len(), 50);
    assert_eq!(tags["cronitor.monitor"], "capped");
    assert_eq!(chars(&tags["cronitor.series"]), 400);
    assert!(tags.keys().all(|k| k.chars().count() <= 64));
    assert!(tags.values().all(|v| chars(v) <= 400));
    let fingerprint = event["fingerprint"].as_array().unwrap();
    assert_eq!(fingerprint.len(), 32);
    assert!(fingerprint.iter().all(|part| chars(part) == 1024));
    assert_eq!(
        event["extra"]["nested"][0][0][0][0][0][0][0][0][0],
        "<nested too deeply>"
    );

    // 3 MB of `extra` in one value: the server keeps 1000 characters of a value
    let trimmed = &envelopes[1].event;
    assert_eq!(chars(&trimmed["extra"]["blob"]), 1000);
    assert_eq!(
        trimmed["extra"]["_trimmed"],
        "1 extra value cut to 1000 characters"
    );
    for envelope in &envelopes {
        assert!(
            envelope.event_bytes <= 200 * 1000,
            "{} bytes",
            envelope.event_bytes
        );
    }
}

#[test]
fn flush_is_true_only_when_every_event_was_accepted() {
    let key = "00000000000000000000000000000011";
    let server = MockServer::start();
    let client = client_for(&server, key);
    let answer = |status: u16| {
        server.mock(|when, then| {
            when.method(POST).path("/e");
            then.status(status);
        })
    };
    let capture = |text: &str| client.capture_message(text, CaptureOptions::new()).unwrap();

    let mut accepted = answer(200);
    capture("accepted");
    assert!(client.flush(FLUSH));
    accepted.delete();

    let mut failing = answer(500);
    capture("refused");
    capture("refused too");
    assert!(!client.flush(FLUSH), "two events were not accepted");
    assert!(client.flush(FLUSH), "they are reported once");
    failing.delete();

    let mut accepted = answer(200);
    capture("accepted again");
    assert!(client.flush(FLUSH));
    accepted.delete();

    let limited = server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(429).header("Retry-After", "30");
    });
    capture("rate limited");
    assert!(!client.flush(FLUSH));
    capture("dropped while rate limited");
    assert!(!client.flush(FLUSH));
    assert_eq!(limited.hits(), 1);
    // every clone of a client shares the queue and so the answer
    assert!(client.clone().flush(FLUSH));
}

#[test]
fn envelope_posts_do_not_follow_redirects() {
    let key = "00000000000000000000000000000005";
    let server = MockServer::start();
    let redirect = server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(307).header("Location", "/elsewhere");
    });
    let elsewhere = server.mock(|when, then| {
        when.path("/elsewhere");
        then.status(200);
    });
    let client = client_for(&server, key);
    client
        .capture_message("hello", CaptureOptions::new())
        .unwrap();
    assert!(!client.flush(FLUSH), "a redirect is not an accepted event");
    assert_eq!(redirect.hits(), 1);
    assert_eq!(elsewhere.hits(), 0);
}

#[test]
fn a_rate_limited_client_drops_events_without_sending_them() {
    let key = "00000000000000000000000000000006";
    let server = MockServer::start();
    let limited = server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(429).header("Retry-After", "30");
    });
    let client = client_for(&server, key);
    client
        .capture_message("first", CaptureOptions::new())
        .unwrap();
    client
        .capture_message("second", CaptureOptions::new())
        .unwrap();
    assert!(!client.flush(FLUSH));
    assert_eq!(limited.hits(), 1);
}

#[test]
fn a_full_queue_drops_events_and_never_blocks_the_caller() {
    let key = "00000000000000000000000000000007";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(200).delay(Duration::from_secs(2));
    });
    let client = client_for(&server, key);

    let started = Instant::now();
    let queued = (0..1_100)
        .filter(|i| {
            client
                .capture_message(format!("event {i}"), CaptureOptions::new())
                .is_some()
        })
        .count();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert!((1_000..=1_001).contains(&queued), "{queued} events queued");
}

#[test]
fn flush_waits_for_a_slow_send_only_as_long_as_the_timeout() {
    let key = "00000000000000000000000000000008";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(200).delay(Duration::from_secs(3));
    });
    let client = client_for(&server, key);
    assert!(client.flush(Duration::from_secs(5)), "nothing is queued");

    client
        .capture_message("slow", CaptureOptions::new())
        .unwrap();
    let started = Instant::now();
    assert!(!client.flush(Duration::from_millis(200)));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn envelopes_time_out_after_the_ingest_timeout() {
    let key = "00000000000000000000000000000009";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/e");
        then.status(200).delay(Duration::from_secs(4));
    });
    let config = Config::new()
        .with_ingest_key(key)
        .with_ingest_url(server.base_url())
        .with_ingest_timeout(Duration::from_millis(100));
    let client = Client::new(config);
    client
        .capture_message("slow", CaptureOptions::new())
        .unwrap();
    let started = Instant::now();
    assert!(
        !client.flush(Duration::from_secs(3)),
        "the queue is empty but the event was not accepted"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[derive(Debug)]
struct DiskFull;

impl std::fmt::Display for DiskFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("disk is full")
    }
}

impl std::error::Error for DiskFull {}

/// An error with `depth` causes below it.
#[derive(Debug)]
struct ImportFailed {
    message: String,
    cause: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl ImportFailed {
    fn chain(depth: usize) -> Self {
        let cause = depth.checked_sub(1).map(|d| Box::new(Self::chain(d)) as _);
        Self {
            message: format!("level {depth}"),
            cause,
        }
    }
}

impl std::fmt::Display for ImportFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ImportFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_deref().map(|cause| cause as _)
    }
}

#[test]
fn capture_error_sends_the_chain_oldest_first_with_the_call_site_stack() {
    let key = "0000000000000000000000000000000a";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);
    let error = ImportFailed {
        message: "import failed".into(),
        cause: Some(Box::new(DiskFull)),
    };

    let event_id = client.capture_error(&error, CaptureOptions::new()).unwrap();
    assert!(client.flush(FLUSH));

    let event = &common::events(key)[0];
    assert_eq!(event["event_id"], event_id.as_str());
    assert_eq!(event["level"], "error");
    assert!(event.get("message").is_none());
    let values = event["exception"]["values"].as_array().unwrap();
    assert_eq!(values.len(), 2, "{values:?}");
    let (cause, raised) = (&values[0], &values[1]);
    let mechanism = json!({"type": "generic", "handled": true});
    assert_eq!(cause["type"], "DiskFull");
    assert_eq!(cause["value"], "disk is full");
    assert_eq!(cause["mechanism"], mechanism);
    assert!(cause.get("stacktrace").is_none());
    assert_eq!(raised["type"], "ImportFailed");
    assert_eq!(raised["module"], "capture");
    assert_eq!(raised["value"], "import failed");
    assert_eq!(raised["mechanism"], mechanism);

    let frames = raised["stacktrace"]["frames"].as_array().unwrap();
    let functions: Vec<&str> = frames
        .iter()
        .map(|f| f["function"].as_str().unwrap())
        .collect();
    assert!(
        !functions.iter().any(|f| f.contains("monitorio::")),
        "SDK frames are left out: {functions:?}"
    );
    let call_site = frames.last().unwrap();
    assert!(
        functions
            .last()
            .unwrap()
            .contains("capture_error_sends_the_chain"),
        "the newest frame is the caller: {functions:?}"
    );
    assert_eq!(call_site["in_app"], true);
    assert!(call_site.get("vars").is_none());
    let build = common::build();
    if build == Build::Lines {
        // the functions of such a build have names without a path
        assert!(call_site.get("module").is_none(), "{call_site}");
    } else {
        assert_eq!(call_site["module"], "capture");
    }
    if build == Build::Bare {
        for key in ["filename", "abs_path", "lineno", "context_line"] {
            assert!(call_site.get(key).is_none(), "{key} in {call_site}");
        }
    } else {
        assert_eq!(call_site["filename"], "tests/capture.rs");
        let abs_path = std::path::Path::new(call_site["abs_path"].as_str().unwrap());
        assert!(abs_path.is_absolute(), "{abs_path:?}");
        assert!(abs_path.ends_with("tests/capture.rs"), "{abs_path:?}");
        assert!(call_site["lineno"].as_u64().unwrap() > 1);
        assert!(
            call_site["context_line"]
                .as_str()
                .unwrap()
                .contains("client.capture_error(&error"),
            "{call_site}"
        );
        assert_eq!(call_site["pre_context"].as_array().unwrap().len(), 5);
        assert_eq!(call_site["post_context"].as_array().unwrap().len(), 5);
    }
    assert!(frames.iter().any(|f| f["in_app"] == false), "{functions:?}");
}

/// Generic, so that current compilers put its type argument in the symbol name.
#[inline(never)]
fn report<E: std::error::Error>(client: &Client, error: &E) {
    client.capture_error(error, CaptureOptions::new()).unwrap();
}

#[test]
fn frames_have_normalized_function_names_and_the_raw_name_beside_them() {
    let key = "0000000000000000000000000000000e";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    report(&client, &DiskFull);
    assert!(client.flush(FLUSH));

    let event = &common::events(key)[0];
    let frames = event["exception"]["values"][0]["stacktrace"]["frames"]
        .as_array()
        .unwrap();
    let functions: Vec<&str> = frames
        .iter()
        .map(|f| f["function"].as_str().unwrap())
        .collect();
    if common::build() == Build::Lines {
        // with line tables only, the compiler's name is `report<capture::DiskFull>`
        let caller = frames.iter().find(|f| f["function"] == "report");
        let caller = caller.unwrap_or_else(|| panic!("no frame is named report: {functions:?}"));
        assert_eq!(caller["raw_function"], "report<capture::DiskFull>");
        assert_eq!(caller["filename"], "tests/capture.rs");
    } else {
        let caller = frames
            .iter()
            .find(|f| f["function"] == "capture::report")
            .unwrap_or_else(|| panic!("no frame is named capture::report: {functions:?}"));
        assert_eq!(caller["module"], "capture");
    }
    let mut raw_names = 0;
    for frame in frames {
        let function = frame["function"].as_str().unwrap();
        for part in ["::<", "#", "{{"] {
            assert!(!function.contains(part), "{part} in {function}");
        }
        if let Some(raw) = frame.get("raw_function") {
            assert_ne!(raw, function);
            raw_names += 1;
        }
    }
    assert!(raw_names > 0, "{functions:?}");
}

mod generated {
    #[inline(never)]
    pub fn report(client: &monitorio::Client) {
        client
            .capture_error(&super::DiskFull, monitorio::CaptureOptions::new())
            .unwrap();
    }
}

#[test]
fn in_app_include_and_exclude_decide_which_frames_are_the_applications() {
    let key = "0000000000000000000000000000000f";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let config = |key: &str| {
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
    };
    // with line tables only, a function is `report`, not `capture::generated::report`
    let lines = common::build() == Build::Lines;
    let short = |function: &str| function.rsplit("::").next().unwrap().to_string();
    let in_app = |event: &Value, function: &str| -> Vec<bool> {
        event["exception"]["values"][0]["stacktrace"]["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| {
                let name = f["function"].as_str().unwrap();
                name.starts_with(function) || lines && name == short(function)
            })
            .map(|f| f["in_app"].as_bool().unwrap())
            .collect()
    };

    let client = Client::new(config(key));
    generated::report(&client);
    assert!(client.flush(FLUSH));
    let event = &common::events(key)[0];
    assert_eq!(in_app(event, "capture::generated::report"), [true]);
    let harness = in_app(event, "test::");
    assert!(
        !harness.is_empty() && !harness.contains(&true),
        "{harness:?}"
    );

    let other = "00000000000000000000000000000010";
    let client = Client::new(
        config(other)
            .with_in_app_include(["test"])
            .with_in_app_exclude(["capture::generated"]),
    );
    generated::report(&client);
    assert!(client.flush(FLUSH));
    let event = &common::events(other)[0];
    // a name without a path is in no module that could be excluded
    assert_eq!(in_app(event, "capture::generated::report"), [lines]);
    let harness = in_app(event, "test::");
    assert!(
        !harness.is_empty() && !harness.contains(&false),
        "{harness:?}"
    );
    let test = "capture::in_app_include_and_exclude_decide_which_frames_are_the_applications";
    let in_test = if common::build() == Build::Bare {
        // the test function is folded into the call of its closure
        in_app(event, &format!("<{test}::{{closure}} as "))
    } else {
        in_app(event, test)
    };
    assert!(in_test.contains(&true), "{in_test:?}");
}

/// An error whose `Debug` form is its message, as hand-written ones often are.
struct UserNotFound(u32);

impl std::fmt::Display for UserNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "user {} not found", self.0)
    }
}

impl std::fmt::Debug for UserNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for UserNotFound {}

#[test]
fn capture_error_names_a_dyn_error_from_the_type_name_in_its_debug_form() {
    let key = "0000000000000000000000000000000b";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let parse: Box<dyn std::error::Error + Send + Sync> = Box::new("x".parse::<u32>().unwrap_err());
    let text: Box<dyn std::error::Error> = "plain text".into();
    let forwarded: Box<dyn std::error::Error> = Box::new(UserNotFound(12345));
    client
        .capture_error(&*forwarded, CaptureOptions::new())
        .unwrap();
    assert!(client.flush(FLUSH));
    let event = common::events(key).pop().unwrap();
    let forwarded = &event["exception"]["values"][0];
    assert_eq!(forwarded["type"], "Error", "not `user`");
    assert_eq!(forwarded["value"], "user 12345 not found");
    client
        .capture_error(&*parse, CaptureOptions::new())
        .unwrap();
    client
        .capture_error(text.as_ref(), CaptureOptions::new().level(Level::Fatal))
        .unwrap();
    assert!(client.flush(FLUSH));

    let events = common::events(key);
    let parse = &events[1]["exception"]["values"][0];
    assert_eq!(parse["type"], "ParseIntError");
    assert_eq!(parse["value"], "invalid digit found in string");
    let text = &events[2]["exception"]["values"][0];
    assert_eq!(text["type"], "Error");
    assert_eq!(text["value"], "plain text");
    assert_eq!(events[2]["level"], "fatal");
}

#[test]
fn capture_error_sends_at_most_ten_chained_errors() {
    let key = "0000000000000000000000000000000c";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let monitor = client.monitor("import-orders").with_env("staging");
    monitor
        .capture_error(&ImportFailed::chain(14), CaptureOptions::new())
        .unwrap();
    assert!(client.flush(FLUSH));

    let event = &common::events(key)[0];
    let values = event["exception"]["values"].as_array().unwrap();
    let messages: Vec<&str> = values
        .iter()
        .map(|v| v["value"].as_str().unwrap())
        .collect();
    assert_eq!(messages.len(), 10);
    assert_eq!(messages[0], "level 5");
    assert_eq!(messages[9], "level 14");
    assert_eq!(event["tags"], json!({"cronitor.monitor": "import-orders"}));
    assert_eq!(event["environment"], "staging");
}

#[derive(Debug)]
enum Hostile {
    PanicsWhenPrinted,
    PanicsInSource,
    Huge,
}

impl std::fmt::Display for Hostile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Hostile::PanicsWhenPrinted => panic!("cannot be printed"),
            Hostile::PanicsInSource => f.write_str("source panics"),
            Hostile::Huge => f.write_str(&"\u{1F980}".repeat(750_000)),
        }
    }
}

impl std::error::Error for Hostile {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Hostile::PanicsInSource => panic!("source cannot be read"),
            _ => None,
        }
    }
}

#[test]
fn hostile_errors_never_panic_and_stay_under_one_megabyte() {
    let key = "0000000000000000000000000000000d";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    client
        .capture_error(&Hostile::PanicsWhenPrinted, CaptureOptions::new())
        .unwrap();
    assert_eq!(
        client.capture_error(&Hostile::PanicsInSource, CaptureOptions::new()),
        None
    );
    client
        .capture_error(&Hostile::Huge, CaptureOptions::new())
        .unwrap();
    assert!(client.flush(FLUSH));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 2);
    let unprintable = &envelopes[0].event["exception"]["values"][0];
    assert_eq!(unprintable["type"], "Hostile");
    assert_eq!(unprintable["value"], "<unprintable capture::Hostile>");
    let huge = &envelopes[1];
    assert!(huge.event_bytes < 1_000_000, "{} bytes", huge.event_bytes);
    let value = huge.event["exception"]["values"][0]["value"]
        .as_str()
        .unwrap();
    assert_eq!(value.chars().count(), 4000);
}
