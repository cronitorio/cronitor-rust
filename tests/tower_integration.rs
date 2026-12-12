#![cfg(feature = "tower")]

mod common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use http::{Request, Response, StatusCode};
use httpmock::prelude::*;
use monitorio::{configure_scope, CaptureOptions, Client, Config, User};
use serde_json::json;
use tower::{ServiceBuilder, ServiceExt};

const FLUSH: Duration = Duration::from_secs(5);

fn client_for(server: &MockServer, ingest_key: &str, send_default_pii: bool) -> Client {
    Client::new(
        Config::new()
            .with_ingest_key(ingest_key)
            .with_ingest_url(server.base_url())
            .with_send_default_pii(send_default_pii),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tower_header_query_and_pii_filtering() {
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);

    let key_no_pii = "32000000000000000000000000000001";
    let key_pii = "32000000000000000000000000000002";
    let client_no_pii = client_for(&server, key_no_pii, false);
    let client_pii = client_for(&server, key_pii, true);

    let build_req = |explicit_ip: bool| {
        let mut req = Request::builder()
            .method("POST")
            .uri("/v1/charge?page=2&token=tok_123&api_key=k_456&secret=s_789&code=c_000")
            .header("Host", "api.example.com")
            .header("X-Forwarded-Proto", "https")
            .header("Authorization", "Bearer top-secret")
            .header("X-Api-Key", "live_key")
            .header("X-Csrf-Token", "csrf_val")
            .header("X-Custom", "visible")
            .header("Cookie", "session_id=sid_999; theme=dark")
            .header("X-Forwarded-For", "198.51.100.1")
            .header("X-Real-IP", "198.51.100.2")
            .body(explicit_ip)
            .unwrap();
        let addr: SocketAddr = "203.0.113.9:54321".parse().unwrap();
        #[cfg(feature = "axum")]
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        #[cfg(not(feature = "axum"))]
        req.extensions_mut().insert(addr);
        req
    };

    let make_svc = |client: Client| {
        let layer = monitorio::tower::MonitorioLayer::new(client.clone());
        ServiceBuilder::new()
            .layer(layer)
            .service_fn(move |req: Request<bool>| {
                let client = client.clone();
                async move {
                    let explicit_ip = *req.body();
                    configure_scope(|scope| {
                        let mut user = User::new().id(if explicit_ip { "u-8" } else { "u-7" });
                        if explicit_ip {
                            user = user.ip_address("10.0.0.1");
                        }
                        scope.set_user(Some(user));
                    });
                    client.capture_message("handled", CaptureOptions::new());
                    Ok::<_, Infallible>(Response::new(()))
                }
            })
    };

    let res = make_svc(client_no_pii.clone())
        .oneshot(build_req(false))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = make_svc(client_pii.clone())
        .oneshot(build_req(false))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = make_svc(client_pii.clone())
        .oneshot(build_req(true))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert!(client_no_pii.flush(FLUSH));
    assert!(client_pii.flush(FLUSH));

    let no_pii_events = common::events(key_no_pii);
    assert_eq!(no_pii_events.len(), 1);
    let ev = &no_pii_events[0];
    assert_eq!(ev["request"]["url"], "https://api.example.com/v1/charge");
    assert_eq!(
        ev["request"]["query_string"],
        "page=[Filtered]&token=[Filtered]&api_key=[Filtered]&secret=[Filtered]&code=[Filtered]"
    );
    assert_eq!(ev["request"]["method"], "POST");
    assert_eq!(ev["request"]["headers"]["authorization"], "[Filtered]");
    assert_eq!(ev["request"]["headers"]["x-api-key"], "[Filtered]");
    assert_eq!(ev["request"]["headers"]["x-csrf-token"], "[Filtered]");
    assert_eq!(ev["request"]["headers"]["x-custom"], "visible");
    assert!(ev["request"]["headers"].get("cookie").is_none());
    assert!(ev["request"]["headers"].get("x-forwarded-for").is_none());
    assert!(ev["request"]["headers"].get("x-real-ip").is_none());
    assert!(ev["request"].get("cookies").is_none());
    assert!(ev["request"].get("env").is_none());
    assert_eq!(ev["user"], json!({"id": "u-7"}));

    let pii_events = common::events(key_pii);
    assert_eq!(pii_events.len(), 2);
    let auto_ip = &pii_events[0];
    assert_eq!(auto_ip["request"]["headers"]["authorization"], "[Filtered]");
    assert_eq!(auto_ip["request"]["headers"]["x-api-key"], "[Filtered]");
    assert_eq!(
        auto_ip["request"]["headers"]["x-forwarded-for"],
        "198.51.100.1"
    );
    assert_eq!(auto_ip["request"]["headers"]["x-real-ip"], "198.51.100.2");
    assert!(auto_ip["request"]["headers"].get("cookie").is_some());
    assert_eq!(
        auto_ip["request"]["cookies"],
        json!({"session_id": "[Filtered]", "theme": "dark"})
    );
    assert_eq!(
        auto_ip["request"]["env"],
        json!({"REMOTE_ADDR": "203.0.113.9"})
    );
    assert_eq!(
        auto_ip["user"],
        json!({"id": "u-7", "ip_address": "203.0.113.9"})
    );

    let explicit_ip = &pii_events[1];
    assert_eq!(
        explicit_ip["user"],
        json!({"id": "u-8", "ip_address": "10.0.0.1"})
    );
}

#[cfg(feature = "axum")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn axum_isolates_concurrent_requests_sets_transaction_and_works_with_catch_panic() {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::Path;
    use axum::routing::get;
    use axum::Router;
    use monitorio::{add_breadcrumb, Breadcrumb, Scope};
    use tokio::sync::Barrier;
    use tower_http::catch_panic::CatchPanicLayer;

    let key = "32000000000000000000000000000003";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key, false);
    client.install_panic_hook();

    configure_scope(Scope::clear);

    let barrier = Arc::new(Barrier::new(2));
    let c1 = client.clone();
    let b1 = barrier.clone();

    let app = Router::new()
        .route(
            "/orders/{id}",
            get(move |Path(id): Path<String>| {
                let client = c1.clone();
                let barrier = b1.clone();
                async move {
                    configure_scope(|scope| {
                        scope.set_user(Some(User::new().id(format!("user-{id}"))));
                    });
                    add_breadcrumb(Breadcrumb::new(format!("step-{id}")));
                    barrier.wait().await;
                    client.capture_message(format!("order-{id}"), CaptureOptions::new());
                    "ok"
                }
            }),
        )
        .route(
            "/panic/{id}",
            get(|Path(id): Path<String>| async move {
                if !id.is_empty() {
                    panic!("boom on {id}");
                }
                ""
            }),
        )
        .layer(monitorio::tower::MonitorioLayer::new(client.clone()))
        .layer(CatchPanicLayer::new());

    let req1 = Request::builder()
        .uri("/orders/1")
        .header("Host", "shop.test")
        .body(Body::empty())
        .unwrap();
    let req2 = Request::builder()
        .uri("/orders/2")
        .header("Host", "shop.test")
        .body(Body::empty())
        .unwrap();

    let (r1, r2) = tokio::join!(app.clone().oneshot(req1), app.clone().oneshot(req2));
    assert_eq!(r1.unwrap().status(), StatusCode::OK);
    assert_eq!(r2.unwrap().status(), StatusCode::OK);

    let panic_req = Request::builder()
        .uri("/panic/99")
        .header("Host", "shop.test")
        .body(Body::empty())
        .unwrap();
    let panic_res = app.clone().oneshot(panic_req).await.unwrap();
    assert_eq!(panic_res.status(), StatusCode::INTERNAL_SERVER_ERROR);

    client.capture_message("outside", CaptureOptions::new());
    assert!(client.flush(FLUSH));

    let events = common::events(key);
    assert_eq!(events.len(), 4);

    let find_msg = |msg: &str| {
        events
            .iter()
            .find(|e| e["message"]["formatted"] == msg)
            .unwrap_or_else(|| panic!("missing event {msg}: {events:?}"))
    };

    let ev1 = find_msg("order-1");
    assert_eq!(ev1["transaction"], "GET /orders/{id}");
    assert_eq!(ev1["user"]["id"], "user-1");
    assert_eq!(ev1["request"]["url"], "http://shop.test/orders/1");
    let crumbs1 = ev1["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs1.len(), 1);
    assert_eq!(crumbs1[0]["message"], "step-1");

    let ev2 = find_msg("order-2");
    assert_eq!(ev2["transaction"], "GET /orders/{id}");
    assert_eq!(ev2["user"]["id"], "user-2");
    assert_eq!(ev2["request"]["url"], "http://shop.test/orders/2");
    let crumbs2 = ev2["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs2.len(), 1);
    assert_eq!(crumbs2[0]["message"], "step-2");

    let panic_ev = events
        .iter()
        .find(|e| e["level"] == "fatal")
        .expect("panic event captured");
    assert_eq!(panic_ev["transaction"], "GET /panic/{id}");
    assert_eq!(panic_ev["request"]["url"], "http://shop.test/panic/99");
    assert_eq!(panic_ev["exception"]["values"][0]["value"], "boom on 99");

    let outside = find_msg("outside");
    assert!(outside.get("request").is_none());
    assert!(outside.get("transaction").is_none());
    assert!(outside.get("user").is_none());
    assert!(outside.get("breadcrumbs").is_none());
}

#[cfg(feature = "axum")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn axum_nested_router_keeps_original_uri_and_sanitizes_forwarded_proto_and_host() {
    use axum::body::Body;
    use axum::extract::Path;
    use axum::routing::get;
    use axum::Router;

    let key = "32000000000000000000000000000004";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key, false);

    let c = client.clone();
    let inner = Router::new()
        .route(
            "/users/{id}",
            get(move |Path(id): Path<String>| {
                let c = c.clone();
                async move {
                    c.capture_message(format!("nested-{id}"), CaptureOptions::new());
                    "ok"
                }
            }),
        )
        .layer(monitorio::tower::MonitorioLayer::new(client.clone()));
    let app = Router::new().nest("/api", inner);

    let req1 = Request::builder()
        .uri("/api/users/7?page=1&otp=123456")
        .header("Host", "shop.test")
        .header("X-Forwarded-Proto", "javascript")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req1).await.unwrap().status(),
        StatusCode::OK
    );

    let req2 = Request::builder()
        .uri("/api/users/8")
        .header("Host", "evil.example/phish?")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(req2).await.unwrap().status(), StatusCode::OK);

    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 2);

    assert_eq!(events[0]["transaction"], "GET /api/users/{id}");
    assert_eq!(events[0]["request"]["url"], "http://shop.test/api/users/7");
    assert_eq!(
        events[0]["request"]["query_string"],
        "page=[Filtered]&otp=[Filtered]"
    );

    assert_eq!(events[1]["transaction"], "GET /api/users/{id}");
    assert_eq!(events[1]["request"]["url"], "/api/users/8");
}
