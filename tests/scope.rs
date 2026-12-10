mod common;

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use cronitor::{
    add_breadcrumb, configure_scope, with_scope, Breadcrumb, CaptureOptions, Client, Config, Level,
    Scope, ScopeFutureExt, User,
};
use httpmock::prelude::*;
use serde_json::{json, Value};

const FLUSH: Duration = Duration::from_secs(5);

fn client_for(server: &MockServer, ingest_key: &str) -> Client {
    Client::new(
        Config::new()
            .with_ingest_key(ingest_key)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    )
}

#[test]
fn scope_merge_precedence_default_contexts_and_breadcrumbs() {
    let key = "20000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    configure_scope(|scope| {
        scope.clear();
        scope.set_user(Some(User::new().id("u-1").email("ada@example.com")));
        scope.set_tag("shared", "from-scope");
        scope.set_tag("scope_only", "yes");
        scope.set_tag("removed", "gone");
        scope.remove_tag("removed");
        scope.set_tag("cronitor.monitor", "scope-monitor");
        scope.set_tag("cronitor.series", "scope-series");
        scope.set_extra("k", "scope");
        scope.set_extra("scope_extra", 1);
        scope.set_context("runtime", json!({"name": "custom-rust", "version": "1"}));
        scope.set_context("custom", json!({"flag": true}));
        scope.set_transaction(Some("GET /items".into()));
        scope.set_fingerprint(Some(vec!["scope-fp".into()]));
        scope.set_level(Some(Level::Warning));
    });

    for i in 0..105 {
        add_breadcrumb(
            Breadcrumb::new(format!("crumb-{i}"))
                .category("step")
                .level(Level::Info)
                .data("idx", i),
        );
    }

    // Scope defaults apply; per-call options override tags, extra, fingerprint and level.
    client
        .capture_message("from scope", CaptureOptions::new())
        .unwrap();
    client
        .capture_message(
            "overridden",
            CaptureOptions::new()
                .monitor("call-monitor")
                .level(Level::Error)
                .tag("shared", "from-call")
                .extra("k", "call")
                .fingerprint(["call-fp"]),
        )
        .unwrap();

    // with_scope isolates temporary mutations and restores outer scope on panic.
    let panicked = panic::catch_unwind(AssertUnwindSafe(|| {
        with_scope(
            |scope| {
                scope.set_tag("temp", "1");
                scope.set_user(Some(User::new().username("temp-user")));
            },
            || {
                client
                    .capture_message("inside with_scope", CaptureOptions::new())
                    .unwrap();
                panic!("unwind with_scope");
            },
        );
    }));
    assert!(panicked.is_err());
    client
        .capture_message("after with_scope", CaptureOptions::new())
        .unwrap();

    assert!(client.flush(FLUSH));
    configure_scope(Scope::clear);

    let events = common::events(key);
    assert_eq!(events.len(), 4);

    let base = &events[0];
    assert_eq!(base["level"], "warning");
    assert_eq!(
        base["user"],
        json!({"id": "u-1", "email": "ada@example.com"})
    );
    assert_eq!(base["tags"]["shared"], "from-scope");
    assert_eq!(base["tags"]["scope_only"], "yes");
    assert!(base["tags"].get("removed").is_none());
    assert!(base["tags"].get("cronitor.monitor").is_none());
    assert!(base["tags"].get("cronitor.series").is_none());
    assert_eq!(base["extra"], json!({"k": "scope", "scope_extra": 1}));
    assert_eq!(base["transaction"], "GET /items");
    assert_eq!(base["fingerprint"], json!(["scope-fp"]));
    assert_eq!(base["contexts"]["os"]["name"], std::env::consts::OS);
    assert_eq!(base["contexts"]["device"]["arch"], std::env::consts::ARCH);
    assert_eq!(
        base["contexts"]["runtime"],
        json!({"name": "custom-rust", "version": "1"})
    );
    assert_eq!(base["contexts"]["custom"], json!({"flag": true}));

    let crumbs = base["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs.len(), 100);
    assert_eq!(crumbs[0]["message"], "crumb-5");
    assert_eq!(crumbs[0]["type"], "default");
    assert_eq!(crumbs[0]["category"], "step");
    assert_eq!(crumbs[0]["level"], "info");
    assert_eq!(crumbs[0]["data"], json!({"idx": 5}));
    assert!(crumbs[0]["timestamp"].as_str().unwrap().ends_with('Z'));
    assert_eq!(crumbs[99]["message"], "crumb-104");

    let overridden = &events[1];
    assert_eq!(overridden["level"], "error");
    assert_eq!(overridden["tags"]["cronitor.monitor"], "call-monitor");
    assert!(overridden["tags"].get("cronitor.series").is_none());
    assert_eq!(overridden["tags"]["shared"], "from-call");
    assert_eq!(overridden["tags"]["scope_only"], "yes");
    assert_eq!(overridden["extra"], json!({"k": "call", "scope_extra": 1}));
    assert_eq!(overridden["fingerprint"], json!(["call-fp"]));

    let scoped = &events[2];
    assert_eq!(scoped["tags"]["temp"], "1");
    assert_eq!(scoped["user"], json!({"username": "temp-user"}));

    let restored = &events[3];
    assert!(restored["tags"].get("temp").is_none());
    assert_eq!(
        restored["user"],
        json!({"id": "u-1", "email": "ada@example.com"})
    );
}

struct NoopWake;

impl Wake for NoopWake {
    fn wake(self: Arc<Self>) {}
}

fn noop_waker() -> Waker {
    Waker::from(Arc::new(NoopWake))
}

struct TwoStepTask {
    step: u8,
    id: &'static str,
    client: Client,
}

impl Future for TwoStepTask {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.step == 0 {
            self.step = 1;
            let id = self.id;
            configure_scope(|s| s.set_tag("polled_by", id));
            add_breadcrumb(Breadcrumb::new(format!("step-1-{id}")));
            Poll::Pending
        } else {
            self.client
                .capture_message(self.id, CaptureOptions::new())
                .unwrap();
            Poll::Ready(())
        }
    }
}

struct PanickingFuture;

impl Future for PanickingFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        panic!("future boom");
    }
}

#[test]
fn bind_scope_isolates_two_interleaved_futures_and_restores_on_panic() {
    let key = "20000000000000000000000000000002";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let mut scope_a = Scope::default();
    scope_a.set_user(Some(User::new().id("alice")));
    scope_a.set_tag("req", "A");

    let mut scope_b = Scope::default();
    scope_b.set_user(Some(User::new().id("bob")));
    scope_b.set_tag("req", "B");

    let mut fut_a = Box::pin(
        TwoStepTask {
            step: 0,
            id: "task-a",
            client: client.clone(),
        }
        .bind_scope(scope_a),
    );
    let mut fut_b = Box::pin(
        TwoStepTask {
            step: 0,
            id: "task-b",
            client: client.clone(),
        }
        .bind_scope(scope_b),
    );

    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);

    assert!(fut_a.as_mut().poll(&mut cx).is_pending());
    assert!(fut_b.as_mut().poll(&mut cx).is_pending());
    assert!(fut_a.as_mut().poll(&mut cx).is_ready());
    assert!(fut_b.as_mut().poll(&mut cx).is_ready());

    // Panicking inside a bound future must restore the outer scope.
    let mut bad_scope = Scope::default();
    bad_scope.set_tag("leaked", "no");
    let mut bad_fut = Box::pin(PanickingFuture.bind_scope(bad_scope));
    let res = panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = bad_fut.as_mut().poll(&mut cx);
    }));
    assert!(res.is_err());
    client
        .capture_message("after-panic", CaptureOptions::new())
        .unwrap();

    assert!(client.flush(FLUSH));

    let events: Vec<Value> = common::events(key);
    assert_eq!(events.len(), 3);

    let ev_a = &events[0];
    assert_eq!(ev_a["message"]["formatted"], "task-a");
    assert_eq!(ev_a["user"]["id"], "alice");
    assert_eq!(ev_a["tags"]["req"], "A");
    assert_eq!(ev_a["tags"]["polled_by"], "task-a");
    assert_eq!(ev_a["breadcrumbs"]["values"].as_array().unwrap().len(), 1);
    assert_eq!(ev_a["breadcrumbs"]["values"][0]["message"], "step-1-task-a");

    let ev_b = &events[1];
    assert_eq!(ev_b["message"]["formatted"], "task-b");
    assert_eq!(ev_b["user"]["id"], "bob");
    assert_eq!(ev_b["tags"]["req"], "B");
    assert_eq!(ev_b["tags"]["polled_by"], "task-b");
    assert_eq!(ev_b["breadcrumbs"]["values"].as_array().unwrap().len(), 1);
    assert_eq!(ev_b["breadcrumbs"]["values"][0]["message"], "step-1-task-b");

    let ev_after = &events[2];
    assert_eq!(ev_after["message"]["formatted"], "after-panic");
    assert!(ev_after["tags"].get("leaked").is_none());
    assert!(ev_after["tags"].get("req").is_none());
}

#[test]
fn configure_scope_keeps_nested_writes_and_visible_scope_during_captures() {
    let key = "20000000000000000000000000000003";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    with_scope(
        |s| s.set_user(Some(User::new().id("bound-user"))),
        || {
            configure_scope(|s| {
                s.set_tag("outer", "1");
                add_breadcrumb(Breadcrumb::new("nested-crumb"));
                configure_scope(|inner| inner.set_tag("nested", "2"));
                client
                    .capture_message("inside-configure", CaptureOptions::new())
                    .unwrap();
            });
            client
                .capture_message("after-configure", CaptureOptions::new())
                .unwrap();
        },
    );

    assert!(client.flush(FLUSH));
    let events = common::events(key);
    assert_eq!(events.len(), 2);

    assert_eq!(events[0]["user"]["id"], "bound-user");
    assert_eq!(events[1]["user"]["id"], "bound-user");
    assert_eq!(events[1]["tags"]["outer"], "1");
    assert_eq!(events[1]["tags"]["nested"], "2");
    let crumbs = events[1]["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs.last().unwrap()["message"], "nested-crumb");
}

/// The README's pattern for code that does not run inside the request's
/// future (`spawn_blocking`, `web::block`, a plain thread): carry the scope
/// over with `with_scope`. What that code writes stays in the copy.
#[test]
fn a_scope_carried_into_a_thread_keeps_that_threads_writes_out_of_the_process_scope() {
    let key = "20000000000000000000000000000077";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = client_for(&server, key);

    let request = with_scope(
        |scope| scope.set_tag("carried_request", "req-77"),
        Scope::current,
    );
    let worker = client.clone();
    std::thread::spawn(move || {
        with_scope(
            |scope| *scope = request,
            || {
                configure_scope(|scope| {
                    scope.set_user(Some(User::new().id("carried-user-77")));
                });
                add_breadcrumb(Breadcrumb::new("carried breadcrumb 77"));
                worker.capture_message("carried 77", CaptureOptions::new());
            },
        )
    })
    .join()
    .unwrap();
    client.capture_message("after 77", CaptureOptions::new());
    assert!(client.flush(FLUSH));

    let events = common::events(key);
    assert_eq!(events.len(), 2);
    let carried = &events[0];
    assert_eq!(carried["tags"]["carried_request"], "req-77");
    assert_eq!(carried["user"]["id"], "carried-user-77");
    let after = &events[1];
    assert!(after["tags"].get("carried_request").is_none());
    assert_ne!(after["user"]["id"], "carried-user-77");
    let crumbs = after["breadcrumbs"]["values"].as_array();
    assert!(!crumbs
        .into_iter()
        .flatten()
        .any(|crumb| crumb["message"] == "carried breadcrumb 77"));
}
