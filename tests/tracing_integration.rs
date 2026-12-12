#![cfg(feature = "tracing")]

mod common;

use std::error::Error as StdError;
use std::fmt;
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{configure_scope, Client, Config, Scope};
use serde_json::json;
use tracing_subscriber::layer::SubscriberExt;

const FLUSH: Duration = Duration::from_secs(5);

fn client_for(server: &MockServer, ingest_key: &str) -> Client {
    Client::new(
        Config::new()
            .with_ingest_key(ingest_key)
            .with_ingest_url(server.base_url())
            // This test crate's name starts with `tracing_`, which the
            // default in-app rule takes for a crate of the `tracing` family.
            .with_in_app_include(["tracing_integration"]),
    )
}

#[derive(Debug)]
struct InnerDbError;

impl fmt::Display for InnerDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("connection reset by peer")
    }
}

impl StdError for InnerDbError {}

#[derive(Debug)]
struct OuterCheckoutError {
    source: InnerDbError,
}

impl fmt::Display for OuterCheckoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("could not persist order")
    }
}

impl StdError for OuterCheckoutError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.source)
    }
}

#[inline(never)]
fn emit_checkout_error(err: &(dyn StdError + 'static)) {
    tracing::error!(
        target: "shop::checkout",
        error = err,
        order_id = 42u64,
        retryable = true,
        "checkout failed"
    );
}

#[test]
fn error_field_captures_chain_with_caller_on_top_and_info_breadcrumb() {
    let key = "30000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let subscriber = tracing_subscriber::registry().with(monitorio::tracing::layer(client.clone()));
    monitorio::with_scope(Scope::clear, || {
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "shop::checkout", step = 1i64, "starting checkout");
            let err = OuterCheckoutError {
                source: InnerDbError,
            };
            emit_checkout_error(&err);
        });
    });

    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];

    assert_eq!(ev["level"], "error");
    assert_eq!(ev["logger"], "shop::checkout");
    assert_eq!(ev["message"]["formatted"], "checkout failed");
    assert_eq!(ev["extra"]["order_id"], 42);
    assert_eq!(ev["extra"]["retryable"], true);
    let loc = ev["extra"]["tracing.location"].as_str().unwrap();
    assert!(
        loc.contains("tracing_integration.rs:"),
        "unexpected location: {loc}"
    );

    let values = ev["exception"]["values"].as_array().unwrap();
    assert_eq!(values.len(), 2);
    assert_eq!(values[0]["type"], "InnerDbError");
    assert_eq!(values[0]["value"], "connection reset by peer");
    assert_eq!(
        values[0]["mechanism"],
        json!({"type": "tracing", "handled": true})
    );
    assert!(values[0].get("stacktrace").is_none());

    assert_eq!(values[1]["type"], "OuterCheckoutError");
    assert_eq!(values[1]["value"], "could not persist order");
    assert_eq!(
        values[1]["mechanism"],
        json!({"type": "tracing", "handled": true})
    );
    let frames = values[1]["stacktrace"]["frames"].as_array().unwrap();
    assert!(!frames.is_empty());
    let top_in_app = frames
        .iter()
        .rev()
        .find(|frame| frame["in_app"] == true)
        .expect("at least one in-app frame");
    let top_fn = top_in_app["function"].as_str().unwrap();
    assert!(
        top_fn.contains("emit_checkout_error"),
        "expected emit_checkout_error on top, got {top_fn}; frames: {frames:?}"
    );
    let top_frame_fn = frames.last().unwrap()["function"].as_str().unwrap();
    assert!(
        !top_frame_fn.contains("tracing::")
            && !top_frame_fn.contains("tracing_core::")
            && !top_frame_fn.contains("tracing_subscriber::")
            && !top_frame_fn.contains("monitorio::"),
        "unexpected tracing/sdk frame on top: {top_frame_fn}"
    );

    let crumbs = ev["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs.len(), 1);
    assert_eq!(crumbs[0]["category"], "shop::checkout");
    assert_eq!(crumbs[0]["level"], "info");
    assert_eq!(crumbs[0]["message"], "starting checkout");
    assert_eq!(crumbs[0]["data"]["step"], 1);
}

#[test]
fn loco_error_msg_mapping_and_filtered_targets() {
    let key = "30000000000000000000000000000002";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let subscriber = tracing_subscriber::registry().with(monitorio::tracing::layer(client.clone()));
    monitorio::with_scope(Scope::clear, || {
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "monitorio::ingest", "sdk internal failure");
            tracing::error!(target: "cronitor::ingest", "legacy sdk internal failure");
            tracing::error!(target: "tower_http::catch_panic", "caught panic");
            tracing::error!(target: "tower_http::trace::on_failure", "response failed");
            tracing::error!(
                target: "loco_rs::controller::middleware::catch_panic",
                "loco caught panic"
            );
            let err_msg = "record not found";
            let err_details = "ModelError(EntityNotFound)";
            tracing::event!(
                target: "my_app::controllers::orders",
                tracing::Level::ERROR,
                error.msg = %err_msg,
                error.details = %err_details,
                "controller_error"
            );
        });
    });

    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];

    assert_eq!(ev["logger"], "my_app::controllers::orders");
    assert_eq!(ev["level"], "error");
    assert_eq!(ev["extra"]["error.details"], "ModelError(EntityNotFound)");

    let values = ev["exception"]["values"].as_array().unwrap();
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["type"], "controller_error");
    assert_eq!(values[0]["value"], "record not found");
    assert_eq!(values[0]["module"], "my_app::controllers::orders");
    assert_eq!(
        values[0]["mechanism"],
        json!({"type": "tracing", "handled": true})
    );
    assert!(values[0].get("stacktrace").is_none());

    let crumbs = ev["breadcrumbs"]["values"].as_array().unwrap();
    let categories: Vec<&str> = crumbs
        .iter()
        .map(|c| c["category"].as_str().unwrap())
        .collect();
    assert_eq!(
        categories,
        vec![
            "tower_http::catch_panic",
            "tower_http::trace::on_failure",
            "loco_rs::controller::middleware::catch_panic",
        ]
    );
}

#[test]
fn custom_event_and_breadcrumb_levels() {
    let key = "30000000000000000000000000000003";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let layer = monitorio::tracing::layer(client.clone())
        .event_level(tracing_core::Level::WARN)
        .breadcrumb_level(tracing_core::Level::DEBUG);
    let subscriber = tracing_subscriber::registry().with(layer);

    monitorio::with_scope(Scope::clear, || {
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target: "app::worker", "ignored trace");
            tracing::debug!(target: "app::worker", "debug crumb");
            tracing::warn!(target: "app::worker", "warn event");
        });
    });

    configure_scope(Scope::clear);
    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev["level"], "warning");
    assert_eq!(ev["message"]["formatted"], "warn event");
    assert!(ev.get("exception").is_none());
    let crumbs = ev["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs.len(), 1);
    assert_eq!(crumbs[0]["level"], "debug");
    assert_eq!(crumbs[0]["message"], "debug crumb");
}

#[test]
fn cronitor_prefixed_user_targets_and_field_caps_are_enforced() {
    let key = "30000000000000000000000000000004";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let subscriber = tracing_subscriber::registry().with(monitorio::tracing::layer(client.clone()));
    let big = "\u{e9}".repeat(600_000);
    monitorio::with_scope(Scope::clear, || {
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "monitorio", "sdk root ignored");
            tracing::error!(target: "cronitor", "legacy sdk root ignored");
            tracing::info!(target: "cronitor_worker::jobs", body = ?big, "big crumb");
            tracing::error!(
                target: "cronitor_worker::jobs",
                blob = %big,
                order = 7i64,
                "user crate error"
            );
        });
    });

    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev["logger"], "cronitor_worker::jobs");
    assert_eq!(ev["extra"]["order"], 7);
    let blob = ev["extra"]["blob"].as_str().unwrap();
    assert!(blob.len() <= 8 * 1024);
    // The layer cuts the field to 8 KiB with "..."; the event then keeps
    // the first 1000 characters of an extra value and says so in `_trimmed`.
    assert_eq!(blob.chars().count(), 1000);
    assert!(blob.chars().all(|c| c == '\u{e9}'));
    assert_eq!(
        ev["extra"]["_trimmed"],
        "1 extra value cut to 1000 characters"
    );
    let crumbs = ev["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs.len(), 1);
    let crumb_body = crumbs[0]["data"]["body"].as_str().unwrap();
    assert!(crumb_body.len() <= 8 * 1024);
    assert!(crumb_body.ends_with("..."));
}

/// What `loco_rs::Error::InternalServerError` prints with `{:?}`.
#[derive(Debug)]
struct InternalServerError;

#[test]
fn loco_controller_error_after_a_caught_panic_is_only_a_breadcrumb() {
    let key = "30000000000000000000000000000005";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let subscriber = tracing_subscriber::registry().with(monitorio::tracing::layer(client.clone()));
    monitorio::with_scope(Scope::clear, || {
        tracing::subscriber::with_default(subscriber, || {
            // Loco's catch_panic logs the panic, then turns it into
            // `Error::InternalServerError`, whose response logs this line.
            tracing::event!(
                target: "loco_rs::controller::middleware::catch_panic",
                tracing::Level::ERROR,
                err.msg = "order 7 exploded",
                "server_panic"
            );
            tracing::event!(
                target: "loco_rs::controller",
                tracing::Level::ERROR,
                error.msg = %"internal server error",
                error.details = ?InternalServerError,
                "controller_error"
            );
            // any other controller error is still an event
            tracing::event!(
                target: "loco_rs::controller",
                tracing::Level::ERROR,
                error.msg = %"record not found",
                error.details = ?"Model(EntityNotFound)",
                "controller_error"
            );
        });
    });

    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 1, "{events:?}");
    let values = events[0]["exception"]["values"].as_array().unwrap();
    assert_eq!(values[0]["value"], "record not found");
    let crumbs = events[0]["breadcrumbs"]["values"].as_array().unwrap();
    let messages: Vec<_> = crumbs.iter().map(|c| c["message"].clone()).collect();
    assert_eq!(messages, [json!("server_panic"), json!("controller_error")]);
}

#[test]
fn addresses_and_secrets_in_log_text_are_filtered_without_pii() {
    let key = "30000000000000000000000000000006";
    let pii_key = "30000000000000000000000000000007";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);
    let pii_client = Client::new(
        Config::new()
            .with_ingest_key(pii_key)
            .with_ingest_url(server.base_url())
            .with_send_default_pii(true),
    );

    for client in [&client, &pii_client] {
        let subscriber =
            tracing_subscriber::registry().with(monitorio::tracing::layer(client.clone()));
        monitorio::with_scope(Scope::clear, || {
            tracing::subscriber::with_default(subscriber, || {
                tracing::info!(
                    peer = "10.1.2.3",
                    api_token = "tok-123",
                    note = "Authorization: Bearer abc.def",
                    count = 3,
                    "login by jane@mail.example from 192.168.0.9 at 12:34:56"
                );
                tracing::error!("cannot reach fe80::1 for jane@mail.example");
            });
        });
        assert!(client.flush(FLUSH));
    }

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(
        ev["message"]["formatted"],
        "cannot reach [Filtered] for [Filtered]"
    );
    let crumb = &ev["breadcrumbs"]["values"][0];
    assert_eq!(
        crumb["message"],
        "login by [Filtered] from [Filtered] at 12:34:56"
    );
    assert_eq!(crumb["data"]["peer"], "[Filtered]");
    assert_eq!(crumb["data"]["api_token"], "[Filtered]");
    assert_eq!(crumb["data"]["note"], "Authorization: Bearer [Filtered]");
    assert_eq!(crumb["data"]["count"], 3);

    // with PII the addresses stay, the credentials do not
    let events = common::events(pii_key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(
        ev["message"]["formatted"],
        "cannot reach fe80::1 for jane@mail.example"
    );
    let crumb = &ev["breadcrumbs"]["values"][0];
    assert_eq!(
        crumb["message"],
        "login by jane@mail.example from 192.168.0.9 at 12:34:56"
    );
    assert_eq!(crumb["data"]["peer"], "10.1.2.3");
    assert_eq!(crumb["data"]["api_token"], "[Filtered]");
    assert_eq!(crumb["data"]["note"], "Authorization: Bearer [Filtered]");
}
