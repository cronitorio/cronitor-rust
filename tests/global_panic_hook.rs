//! In its own test binary: installing the global panic hook affects the whole process.
mod common;

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use cronitor::{Client, Config, Scope, ScopeFutureExt, User};
use httpmock::prelude::*;
use serde_json::json;

struct NoopWake;

impl Wake for NoopWake {
    fn wake(self: Arc<Self>) {}
}

struct PanicInPoll;

impl Future for PanicInPoll {
    type Output = ();

    #[inline(never)]
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        panic_site_in_future();
        Poll::Ready(())
    }
}

#[inline(never)]
fn panic_site_in_future() {
    panic!("boom from bound task");
}

#[test]
fn global_panic_hook_sends_one_fatal_event_with_scope_and_dedupes_with_job() {
    static PREVIOUS_HITS: AtomicUsize = AtomicUsize::new(0);
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        PREVIOUS_HITS.fetch_add(1, Ordering::SeqCst);
        previous(info);
    }));

    let key1 = "30000000000000000000000000000001";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    let client1 = Client::new(
        Config::new()
            .with_api_key("panic-api-key")
            .with_ingest_key(key1)
            .with_ingest_url(server.base_url()),
    );
    client1.install_panic_hook();

    // 1. Panic inside a bind_scope future sends one fatal event carrying the bound scope.
    let mut scope = Scope::default();
    scope.set_user(Some(User::new().id("req-user")));
    scope.set_tag("route", "/checkout");
    let mut fut = Box::pin(PanicInPoll.bind_scope(scope));
    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = Context::from_waker(&waker);
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = fut.as_mut().poll(&mut cx);
    }));
    assert!(outcome.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 1);

    let events = common::events(key1);
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["level"], "fatal");
    assert_eq!(event["user"], json!({"id": "req-user"}));
    assert_eq!(event["tags"]["route"], "/checkout");
    let exc = &event["exception"]["values"][0];
    assert_eq!(exc["type"], "panic");
    assert_eq!(exc["value"], "boom from bound task");
    assert_eq!(exc["mechanism"], json!({"type": "panic", "handled": false}));
    let frames = exc["stacktrace"]["frames"].as_array().unwrap();
    let functions: Vec<&str> = frames
        .iter()
        .map(|f| f["function"].as_str().unwrap())
        .collect();
    let top_in_app = frames
        .iter()
        .rfind(|f| f["in_app"] == true)
        .expect("an in_app frame");
    assert!(
        top_in_app["function"]
            .as_str()
            .unwrap()
            .contains("panic_site_in_future"),
        "expected panic site on top, got {functions:?}"
    );
    for forbidden in [
        "cronitor::",
        "core::panicking::",
        "rust_begin_unwind",
        "panic_with_hook",
        "std::panicking::begin_panic",
    ] {
        assert!(
            !functions
                .iter()
                .any(|f| f.starts_with(forbidden) || f.ends_with(forbidden)),
            "{forbidden} leaked into frames: {functions:?}"
        );
    }

    // 2. Panic inside Client::job with capture on sends exactly one event bound to the job.
    let job_outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        client1.job::<(), String, _>("panicking-job", || panic!("inside job boom"))
    }));
    assert!(job_outcome.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 2);

    let events = common::events(key1);
    assert_eq!(events.len(), 2, "must not double-send panic inside job");
    let job_event = &events[1];
    assert_eq!(job_event["level"], "fatal");
    assert_eq!(job_event["tags"]["cronitor.monitor"], "panicking-job");
    assert!(job_event["tags"]["cronitor.series"].is_string());
    assert_eq!(
        job_event["exception"]["values"][0]["value"],
        "inside job boom"
    );

    // 3. Re-installing with a second client replaces the client used by the hook.
    let key2 = "30000000000000000000000000000002";
    let client2 = Client::new(
        Config::new()
            .with_ingest_key(key2)
            .with_ingest_url(server.base_url()),
    );
    client2.install_panic_hook();
    let replaced = panic::catch_unwind(AssertUnwindSafe(|| panic!("for client 2")));
    assert!(replaced.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 3);
    assert_eq!(common::events(key1).len(), 2);
    let events2 = common::events(key2);
    assert_eq!(events2.len(), 1);
    assert_eq!(
        events2[0]["exception"]["values"][0]["value"],
        "for client 2"
    );
}
