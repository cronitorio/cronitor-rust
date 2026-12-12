#![cfg(feature = "actix")]

mod common;

use std::error::Error as StdError;
use std::fmt;
use std::net::SocketAddr;
use std::panic::{self, AssertUnwindSafe};
use std::time::Duration;

use actix_web::http::StatusCode;
use actix_web::test::{call_service, init_service, TestRequest};
use actix_web::{web, App, Error as ActixError, HttpResponse, ResponseError};
use httpmock::prelude::*;
use monitorio::{configure_scope, CaptureOptions, Client, Config, Scope, User};
use serde_json::json;

const FLUSH: Duration = Duration::from_secs(5);

fn client_for(server: &MockServer, ingest_key: &str, send_default_pii: bool) -> Client {
    Client::new(
        Config::new()
            .with_ingest_key(ingest_key)
            .with_ingest_url(server.base_url())
            .with_send_default_pii(send_default_pii),
    )
}

#[derive(Debug)]
struct InnerCause;

impl fmt::Display for InnerCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("disk full")
    }
}

impl StdError for InnerCause {}

#[derive(Debug)]
struct StorageFailure {
    source: InnerCause,
}

impl fmt::Display for StorageFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("could not write blob")
    }
}

impl StdError for StorageFailure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.source)
    }
}

async fn panic_handler() -> HttpResponse {
    panic!("actix handler boom");
}

#[test]
fn actix_captures_5xx_ignores_4xx_and_captures_handler_panic_with_request() {
    actix_web::rt::System::new().block_on(async {
        let key = "33000000000000000000000000000001";
        let server = MockServer::start();
        common::collect_envelopes(&server, "/e", 200);
        let client = client_for(&server, key, false);
        client.install_panic_hook();
        configure_scope(Scope::clear);

        let app = init_service(
            App::new()
                .wrap(monitorio::actix::Monitorio::new(client.clone()))
                .route(
                    "/orders/{id}/explode",
                    web::get().to(|| async {
                        let err: Box<dyn StdError + 'static> =
                            Box::new(StorageFailure { source: InnerCause });
                        Err::<HttpResponse, ActixError>(ActixError::from(err))
                    }),
                )
                .route(
                    "/orders/{id}/missing",
                    web::get().to(|| async {
                        Err::<HttpResponse, ActixError>(actix_web::error::ErrorNotFound(
                            "no such order",
                        ))
                    }),
                )
                .route("/orders/{id}/panic", web::get().to(panic_handler)),
        )
        .await;

        let peer: SocketAddr = "203.0.113.42:9000".parse().unwrap();

        let req_500 = TestRequest::get()
            .uri("/orders/7/explode?token=secret_tok&page=1")
            .insert_header(("Authorization", "Bearer top-secret"))
            .insert_header(("Cookie", "session=s1; lang=en"))
            .peer_addr(peer)
            .to_request();
        let res_500 = call_service(&app, req_500).await;
        assert_eq!(res_500.status().as_u16(), 500);

        let req_404 = TestRequest::get()
            .uri("/orders/7/missing")
            .peer_addr(peer)
            .to_request();
        let res_404 = call_service(&app, req_404).await;
        assert_eq!(res_404.status().as_u16(), 404);

        let req_panic = TestRequest::get()
            .uri("/orders/9/panic")
            .peer_addr(peer)
            .to_request();
        let fut = call_service(&app, req_panic);
        let panicked = panic::catch_unwind(AssertUnwindSafe(|| {
            futures_poll_block_on_local(fut);
        }));
        assert!(panicked.is_err());

        assert!(client.flush(FLUSH));
        let events = common::events(key);
        assert_eq!(events.len(), 2, "expected 5xx and panic only: {events:?}");

        let err_ev = &events[0];
        assert_eq!(err_ev["level"], "error");
        assert_eq!(err_ev["transaction"], "GET /orders/{id}/explode");
        assert_eq!(err_ev["request"]["method"], "GET");
        assert!(err_ev["request"]["url"]
            .as_str()
            .unwrap()
            .ends_with("/orders/7/explode"));
        assert_eq!(
            err_ev["request"]["query_string"],
            "token=[Filtered]&page=[Filtered]"
        );
        assert_eq!(err_ev["request"]["headers"]["authorization"], "[Filtered]");
        assert!(err_ev["request"]["headers"].get("cookie").is_none());
        assert!(err_ev["request"].get("env").is_none());

        let values = err_ev["exception"]["values"].as_array().unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["type"], "InnerCause");
        assert_eq!(values[0]["value"], "disk full");
        assert_eq!(
            values[0]["mechanism"],
            json!({"type": "actix", "handled": false})
        );
        assert!(values[0].get("stacktrace").is_none());
        assert_eq!(values[1]["type"], "StorageFailure");
        assert_eq!(values[1]["value"], "could not write blob");
        assert_eq!(
            values[1]["mechanism"],
            json!({"type": "actix", "handled": false})
        );
        assert!(values[1].get("stacktrace").is_none());

        let panic_ev = &events[1];
        assert_eq!(panic_ev["level"], "fatal");
        assert_eq!(panic_ev["transaction"], "GET /orders/{id}/panic");
        assert!(panic_ev["request"]["url"]
            .as_str()
            .unwrap()
            .ends_with("/orders/9/panic"));
        assert_eq!(panic_ev["exception"]["values"][0]["type"], "panic");
        assert_eq!(
            panic_ev["exception"]["values"][0]["value"],
            "actix handler boom"
        );
    });
}

fn futures_poll_block_on_local<F: std::future::Future>(fut: F) -> F::Output {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }

    let waker = Waker::from(Arc::new(Noop));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(out) = Pin::as_mut(&mut fut).poll(&mut cx) {
            return out;
        }
    }
}

#[test]
fn actix_with_send_default_pii_sends_cookies_remote_addr_and_user_ip() {
    actix_web::rt::System::new().block_on(async {
        let key = "33000000000000000000000000000002";
        let server = MockServer::start();
        common::collect_envelopes(&server, "/e", 200);
        let client = client_for(&server, key, true);
        configure_scope(Scope::clear);

        let c = client.clone();
        let app = init_service(
            App::new()
                .wrap(monitorio::actix::Monitorio::new(client.clone()))
                .route(
                    "/profile",
                    web::get().to(move || {
                        let client = c.clone();
                        async move {
                            configure_scope(|scope| {
                                scope.set_user(Some(User::new().id("u-42")));
                            });
                            client.capture_message("profile hit", CaptureOptions::new());
                            HttpResponse::Ok().finish()
                        }
                    }),
                ),
        )
        .await;

        let peer: SocketAddr = "203.0.113.88:4444".parse().unwrap();
        let req = TestRequest::get()
            .uri("/profile")
            .insert_header(("Cookie", "session_token=secret; theme=light"))
            .peer_addr(peer)
            .to_request();
        let res = call_service(&app, req).await;
        assert_eq!(res.status().as_u16(), 200);

        assert!(client.flush(FLUSH));
        let events = common::events(key);
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(
            ev["request"]["cookies"],
            json!({"session_token": "[Filtered]", "theme": "light"})
        );
        assert_eq!(ev["request"]["env"], json!({"REMOTE_ADDR": "203.0.113.88"}));
        assert_eq!(
            ev["user"],
            json!({"id": "u-42", "ip_address": "203.0.113.88"})
        );
    });
}

#[derive(Debug)]
enum CustomAppError {
    Storage(StorageFailure),
}

impl fmt::Display for CustomAppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("app storage failed")
    }
}

impl StdError for CustomAppError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            CustomAppError::Storage(err) => Some(err),
        }
    }
}

impl ResponseError for CustomAppError {
    fn status_code(&self) -> StatusCode {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

#[test]
fn actix_with_error_type_walks_custom_response_error_source_chain() {
    actix_web::rt::System::new().block_on(async {
        let key = "33000000000000000000000000000003";
        let server = MockServer::start();
        common::collect_envelopes(&server, "/e", 200);
        let client = client_for(&server, key, false);
        configure_scope(Scope::clear);

        let app = init_service(
            App::new()
                .wrap(
                    monitorio::actix::Monitorio::new(client.clone())
                        .with_error_type::<CustomAppError>(),
                )
                .route(
                    "/custom",
                    web::get().to(|| async {
                        Err::<HttpResponse, CustomAppError>(CustomAppError::Storage(
                            StorageFailure { source: InnerCause },
                        ))
                    }),
                ),
        )
        .await;

        let res = call_service(&app, TestRequest::get().uri("/custom").to_request()).await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);

        assert!(client.flush(FLUSH));
        let events = common::events(key);
        assert_eq!(events.len(), 1);
        let values = events[0]["exception"]["values"].as_array().unwrap();
        assert_eq!(values.len(), 3);
        assert_eq!(values[0]["type"], "InnerCause");
        assert_eq!(values[0]["value"], "disk full");
        assert_eq!(values[1]["type"], "StorageFailure");
        assert_eq!(values[1]["value"], "could not write blob");
        assert_eq!(values[2]["type"], "Storage");
        assert_eq!(values[2]["value"], "app storage failed");
    });
}
