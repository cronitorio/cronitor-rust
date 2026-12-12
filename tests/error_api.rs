use std::time::Duration;

use httpmock::Method::PATCH;
use httpmock::prelude::*;
use monitorio::{
    Client, Config, Error, ErrorAppListOptions, ErrorEventsOptions, ErrorGroupListOptions,
};
use serde_json::{json, Value};

const API_KEY: &str = "error-api-key";
const EXPECTED_AUTH: &str = "Basic ZXJyb3ItYXBpLWtleTo=";

fn client(server: &MockServer) -> Client {
    Client::new(Config::new().with_api_key(API_KEY))
        .with_monitor_api_url(server.url("/api/monitors"))
        .with_retry_backoff(Duration::from_millis(1))
}

fn rows(prefix: &str, count: usize) -> Vec<Value> {
    (0..count)
        .map(|i| json!({"key": format!("{prefix}{i}")}))
        .collect()
}

#[test]
fn error_apps_are_created_fetched_updated_rotated_and_deleted() {
    let server = MockServer::start();
    let create = server.mock(|when, then| {
        when.method(POST)
            .path("/api/error-apps")
            .header("Authorization", EXPECTED_AUTH)
            .header("Content-Type", "application/json")
            .json_body(json!({"name": "Billing", "environments": ["production"]}));
        then.status(201)
            .json_body(json!({"key": "app_1", "name": "Billing", "ingest_key": "k1"}));
    });
    let get = server.mock(|when, then| {
        when.method(GET).path("/api/error-apps/app_1");
        then.status(200)
            .json_body(json!({"key": "app_1", "name": "Billing"}));
    });
    let update = server.mock(|when, then| {
        when.method(PATCH)
            .path("/api/error-apps/app_1")
            .json_body(json!({"name": "Payments"}));
        then.status(200)
            .json_body(json!({"key": "app_1", "name": "Payments"}));
    });
    let rotate = server.mock(|when, then| {
        when.method(POST).path("/api/error-apps/app_1/rotate-key");
        then.status(200)
            .json_body(json!({"key": "app_1", "ingest_key": "k2"}));
    });
    let delete = server.mock(|when, then| {
        when.method(DELETE).path("/api/error-apps/app_1");
        then.status(204);
    });
    let client = client(&server);

    let mut app = client
        .create_error_app("Billing", json!({"environments": ["production"]}))
        .unwrap();
    assert_eq!(app.key(), "app_1");
    assert_eq!(app.data().unwrap()["ingest_key"], "k1");
    assert_eq!(
        client.error_app("app_1").fetch().unwrap()["name"],
        "Billing"
    );
    assert_eq!(
        app.update(json!({"name": "Payments"})).unwrap()["name"],
        "Payments"
    );
    assert_eq!(app.rotate_key().unwrap()["ingest_key"], "k2");
    assert_eq!(app.data().unwrap()["ingest_key"], "k2");
    app.delete().unwrap();
    for mock in [create, get, update, rotate, delete] {
        mock.assert();
    }
}

#[test]
fn error_app_failures_map_to_sdk_errors() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path("/api/error-apps/missing");
        then.status(404).body("not found");
    });
    server.mock(|when, then| {
        when.method(PATCH).path("/api/error-apps/missing");
        then.status(422).body("name is required");
    });
    let rejected = server.mock(|when, then| {
        when.method(POST).path("/api/error-apps");
        then.status(403).body("forbidden");
    });
    let client = client(&server);

    let mut missing = client.error_app("missing");
    assert!(matches!(missing.fetch(), Err(Error::ErrorAppNotFound(key)) if key == "missing"));
    assert!(
        matches!(missing.update(json!({})), Err(Error::ApiValidation(body)) if body == "name is required")
    );
    assert!(matches!(
        client.create_error_app("x", Value::Null),
        Err(Error::Authentication(_))
    ));
    let no_key = Client::new(Config::new()).with_monitor_api_url(server.url("/api/monitors"));
    assert!(matches!(
        no_key.error_app("a").delete(),
        Err(Error::Authentication(_))
    ));
    rejected.assert_hits(1);
}

#[test]
fn creating_an_error_app_is_not_retried_after_a_server_error() {
    let server = MockServer::start();
    let create = server.mock(|when, then| {
        when.method(POST).path("/api/error-apps");
        then.status(502);
    });
    let result = client(&server).create_error_app("Billing", Value::Null);
    assert!(matches!(result, Err(Error::Api(_))));
    create.assert_hits(1);
}

#[test]
fn listing_every_page_returns_every_row_with_at_most_200_per_page() {
    let server = MockServer::start();
    let first = server.mock(|when, then| {
        when.method(GET)
            .path("/api/error-apps")
            .query_param("page", "1")
            .query_param("pageSize", "200");
        then.status(200)
            .json_body(json!({"error_apps": rows("a", 200)}));
    });
    let second = server.mock(|when, then| {
        when.method(GET)
            .path("/api/error-apps")
            .query_param("page", "2")
            .query_param("pageSize", "200");
        then.status(200)
            .json_body(json!({"error_apps": rows("b", 3)}));
    });
    let apps = client(&server)
        .list_error_apps(
            ErrorAppListOptions::new()
                .page_size(500)
                .auto_paginate(true),
        )
        .unwrap();
    first.assert();
    second.assert();
    assert_eq!(apps.len(), 203);
    assert_eq!(apps[202].key(), "b2");
    assert_eq!(apps[0].data().unwrap()["key"], "a0");
}

#[test]
fn error_groups_are_listed_with_filters() {
    let server = MockServer::start();
    let list = server.mock(|when, then| {
        when.method(GET)
            .path("/api/errors")
            .header("Authorization", EXPECTED_AUTH)
            .query_param("app", "app_1")
            .query_param("env", "production")
            .query_param("status", "unresolved")
            .query_param("level", "error")
            .query_param("start", "2026-12-01")
            .query_param("end", "2026-12-04")
            .query_param("q", "timeout")
            .query_param("orderBy", "-last_seen")
            .query_param("page", "2")
            .query_param("pageSize", "10")
            .matches(|req| req.query_params.as_ref().map_or(0, Vec::len) == 10);
        then.status(200)
            .json_body(json!({"errors": rows("err_", 2), "page": 2}));
    });
    let options = ErrorGroupListOptions::new()
        .app("app_1")
        .env("production")
        .status("unresolved")
        .level("error")
        .start("2026-12-01")
        .end("2026-12-04")
        .q("timeout")
        .order_by("-last_seen")
        .page(2)
        .page_size(10);
    let groups = client(&server).list_error_groups(options).unwrap();
    list.assert();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[1].key(), "err_1");
}

#[test]
fn an_error_group_is_fetched_updated_and_its_events_read() {
    let server = MockServer::start();
    let get = server.mock(|when, then| {
        when.method(GET).path("/api/errors/err_1");
        then.status(200)
            .json_body(json!({"key": "err_1", "status": "unresolved"}));
    });
    let update = server.mock(|when, then| {
        when.method(PATCH)
            .path("/api/errors/err_1")
            .json_body(json!({"status": "resolved", "env": "production"}));
        then.status(200)
            .json_body(json!({"key": "err_1", "status": "resolved"}));
    });
    let events = server.mock(|when, then| {
        when.method(GET)
            .path("/api/errors/err_1/events")
            .query_param("limit", "5")
            .query_param("env", "production")
            .query_param("app", "app_1")
            .query_param("cursor", "c1")
            .matches(|req| req.query_params.as_ref().map_or(0, Vec::len) == 4);
        then.status(200)
            .json_body(json!({"events": [{"event_id": "e1"}], "next_cursor": null}));
    });
    let event = server.mock(|when, then| {
        when.method(GET).path("/api/errors/err_1/events/e1");
        then.status(200).json_body(json!({"event_id": "e1"}));
    });
    server.mock(|when, then| {
        when.method(GET).path("/api/errors/err_1/events/gone");
        then.status(404);
    });
    let client = client(&server);

    let mut group = client.error_group("err_1");
    assert_eq!(group.fetch().unwrap()["status"], "unresolved");
    assert_eq!(
        group.update("resolved", Some("production")).unwrap()["status"],
        "resolved"
    );
    let options = ErrorEventsOptions::new()
        .limit(5)
        .env("production")
        .app("app_1")
        .cursor("c1");
    assert_eq!(
        group.events(options).unwrap()["events"][0]["event_id"],
        "e1"
    );
    assert_eq!(group.event("e1").unwrap()["event_id"], "e1");
    assert!(matches!(
        group.event("gone"),
        Err(Error::ErrorGroupNotFound(_))
    ));
    for mock in [get, update, events, event] {
        mock.assert();
    }
}
