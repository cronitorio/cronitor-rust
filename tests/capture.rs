mod common;

use std::time::{Duration, Instant};

use cronitor::{CaptureOptions, Client, Config, Level};
use httpmock::prelude::*;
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
    assert_eq!(envelope.headers["user-agent"], "cronitor-rust");
    assert_eq!(
        envelope.headers["x-sentry-auth"],
        format!(
            "Sentry sentry_key={key}, sentry_version=7, sentry_client=cronitor-rust/{}",
            env!("CARGO_PKG_VERSION")
        )
    );
    let sdk = json!({"name": "cronitor-rust", "version": env!("CARGO_PKG_VERSION")});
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
        .fingerprint((0..40).map(|_| big.clone()));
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

    let trimmed = &envelopes[1].event;
    assert_eq!(
        trimmed["extra"],
        json!({"_trimmed": "extra dropped: event over 900 KB"})
    );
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
    assert!(client.flush(FLUSH));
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
    assert!(client.flush(FLUSH));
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
    assert!(client.flush(Duration::from_secs(3)));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}
