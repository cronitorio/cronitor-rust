#![cfg(feature = "tracing")]
//! The SDK's own log records, and those of its HTTP client, reach the
//! `tracing` layer through the `log` bridge (`tracing-log`'s `LogTracer`,
//! which `tracing_subscriber`'s `.init()` installs). None of them may become
//! a breadcrumb or an event: the ping URL holds the API key.

mod common;

use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config, Monitor};
use serde_json::Value;
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

const FLUSH: Duration = Duration::from_secs(5);
const API_KEY: &str = "SECRETAPIKEY1234567890abcdef0000";

fn bridge() {
    // One global logger per test binary; every test here wants the same.
    let _ = tracing_log::LogTracer::init();
}

fn client_for(server: &MockServer, ingest_key: &str) -> Client {
    Client::new(
        Config::new()
            .with_api_key(API_KEY)
            .with_ingest_key(ingest_key)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    )
}

fn with_layer<R>(client: &Client, f: impl FnOnce() -> R) -> R {
    let subscriber = tracing_subscriber::registry()
        .with(monitorio::tracing::layer(client.clone()).breadcrumb_level(Level::DEBUG));
    tracing::subscriber::with_default(subscriber, f)
}

fn texts(event: &Value) -> String {
    serde_json::to_string(event).unwrap()
}

#[test]
fn http_client_debug_lines_of_a_ping_never_become_breadcrumbs() {
    bridge();
    let ingest_key = "50000000000000000000000000000001";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains(format!("/p/{API_KEY}/"));
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, ingest_key);

    monitorio::with_scope(monitorio::Scope::clear, || {
        with_layer(&client, || {
            let monitor: Monitor = client.monitor("heartbeat");
            monitor.ping(monitorio::PingOptions::new()).unwrap();
            log::debug!(target: "app::jobs", "app debug line");
            client.capture_message("after the ping", CaptureOptions::new());
        });
    });
    assert!(client.flush(FLUSH));

    let events = common::events(ingest_key);
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert!(!texts(event).contains(API_KEY), "{event}");
    let crumbs = event["breadcrumbs"]["values"].as_array().unwrap();
    // the application's own bridged line is kept, under its own target
    assert_eq!(crumbs.len(), 1, "{crumbs:?}");
    assert_eq!(crumbs[0]["message"], "app debug line");
    assert_eq!(crumbs[0]["category"], "app::jobs");
}

#[test]
fn the_sdks_own_error_lines_never_become_events() {
    bridge();
    let ingest_key = "50000000000000000000000000000002";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains(format!("/p/{API_KEY}/"));
        then.status(404).body("no such monitor");
    });
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, ingest_key);
    let no_key = Client::new(Config::new().with_panic_hook(false));

    monitorio::with_scope(monitorio::Scope::clear, || {
        with_layer(&client, || {
            // the run and complete pings fail, and the job logs it
            let done: Result<(), String> = client.job("nightly-import", || Ok(()));
            done.unwrap();
            // without a key every ping logs an error
            no_key
                .monitor("heartbeat")
                .ping(monitorio::PingOptions::new())
                .unwrap();
            no_key
                .monitor("heartbeat")
                .ping(monitorio::PingOptions::new())
                .unwrap();
        });
    });
    assert!(client.flush(FLUSH));

    let events = common::events(ingest_key);
    assert!(events.is_empty(), "{events:?}");
}
