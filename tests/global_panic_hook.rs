//! In its own test binary: installing the global panic hook affects the whole process.
mod common;

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use cronitor::{
    configure_scope, with_scope, CaptureOptions, Client, Config, Level, Scope, ScopeFutureExt, User,
};
use httpmock::prelude::*;
use serde_json::json;

#[derive(Debug)]
struct Plain(&'static str);

impl std::fmt::Display for Plain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Plain {}

#[derive(Debug)]
struct PanickingDisplay;

impl std::fmt::Display for PanickingDisplay {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("display boom");
    }
}

impl std::error::Error for PanickingDisplay {}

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

static HOOK_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn global_panic_hook_sends_one_fatal_event_with_scope_and_dedupes_with_job() {
    let _guard = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

    // 1. Panic inside a bind_scope future sends one fatal event carrying the bound scope,
    //    even when the scope sets a lower level.
    let mut scope = Scope::default();
    scope.set_user(Some(User::new().id("req-user")));
    scope.set_tag("route", "/checkout");
    scope.set_level(Some(Level::Info));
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

    // 4. Re-installing after another library replaces the hook re-arms it without double-sending.
    panic::set_hook(Box::new(|_| {}));
    let uncaptured = panic::catch_unwind(AssertUnwindSafe(|| panic!("while hook replaced")));
    assert!(uncaptured.is_err());
    assert_eq!(common::events(key2).len(), 1);

    client2.install_panic_hook();
    client2.install_panic_hook();
    let rearmed = panic::catch_unwind(AssertUnwindSafe(|| panic!("after rearm")));
    assert!(rearmed.is_err());
    let events2 = common::events(key2);
    assert_eq!(events2.len(), 2);
    assert_eq!(events2[1]["exception"]["values"][0]["value"], "after rearm");

    // 5. capture_error + panic with the same text in a job sends both the handled error and the
    //    fatal panic, without Client::job adding a third event.
    let deduped = panic::catch_unwind(AssertUnwindSafe(|| {
        client2.job::<(), String, _>("dedup-job", || {
            client2.capture_error(&Plain("same-job-error"), CaptureOptions::new());
            panic!("same-job-error")
        })
    }));
    assert!(deduped.is_err());
    let same_text: Vec<_> = common::events(key2)
        .into_iter()
        .filter(|e| e["exception"]["values"][0]["value"] == "same-job-error")
        .collect();
    assert_eq!(same_text.len(), 2);
    assert_eq!(same_text[0]["exception"]["values"][0]["type"], "Plain");
    assert_eq!(same_text[0]["level"], "error");
    assert_eq!(same_text[1]["exception"]["values"][0]["type"], "panic");
    assert_eq!(same_text[1]["level"], "fatal");
    assert_eq!(
        same_text[1]["exception"]["values"][0]["mechanism"]["type"],
        "panic"
    );

    // 6. Non-string job panic keeps "job panicked" value and sends once.
    let non_str = panic::catch_unwind(AssertUnwindSafe(|| {
        client2.job::<(), String, _>("any-job", || {
            panic::panic_any(42u8);
        })
    }));
    assert!(non_str.is_err());
    let any_events: Vec<_> = common::events(key2)
        .into_iter()
        .filter(|e| e["tags"]["cronitor.monitor"] == "any-job")
        .collect();
    assert_eq!(any_events.len(), 1);
    assert_eq!(
        any_events[0]["exception"]["values"][0]["value"],
        "job panicked"
    );

    // 7. A panic inside a captured error's Display (caught by the SDK) does not emit a fatal panic event.
    let count_before = common::events(key2).len();
    client2
        .capture_error(&PanickingDisplay, CaptureOptions::new())
        .unwrap();
    assert!(client2.flush(std::time::Duration::from_secs(5)));
    let events_after = common::events(key2);
    assert_eq!(events_after.len(), count_before + 1);
    assert_eq!(
        events_after.last().unwrap()["exception"]["values"][0]["mechanism"]["handled"],
        true
    );

    // 8. Panic inside configure_scope still snapshots the pre-closure scope.
    let in_cfg = panic::catch_unwind(AssertUnwindSafe(|| {
        with_scope(
            |s| s.set_tag("before_panic", "yes"),
            || configure_scope(|_| panic!("boom-in-configure")),
        );
    }));
    assert!(in_cfg.is_err());
    let cfg_event = common::events(key2)
        .into_iter()
        .find(|e| e["exception"]["values"][0]["value"] == "boom-in-configure")
        .expect("panic inside configure_scope captured");
    assert_eq!(cfg_event["tags"]["before_panic"], "yes");
}

#[test]
fn repeated_install_panic_hook_keeps_chain_bounded() {
    let _guard = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    panic::set_hook(Box::new(|_| {}));

    let key = "30000000000000000000000000000003";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url()),
    );
    for _ in 0..100_000 {
        client.install_panic_hook();
    }

    let caught = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| panic::catch_unwind(|| panic!("bounded-hook-chain")).is_err())
        .unwrap()
        .join()
        .unwrap();
    assert!(caught);
    assert!(client.flush(Duration::from_secs(5)));

    let events: Vec<_> = common::events(key)
        .into_iter()
        .filter(|e| e["exception"]["values"][0]["value"] == "bounded-hook-chain")
        .collect();
    assert_eq!(events.len(), 1);
    panic::set_hook(Box::new(|_| {}));
}
