//! In its own test binary: the global panic hook is process-wide state.
mod common;

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{
    configure_scope, with_scope, CaptureOptions, Client, Config, Level, Scope, ScopeFutureExt, User,
};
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

struct CreateClientOnDrop {
    config: Config,
}

impl Drop for CreateClientOnDrop {
    fn drop(&mut self) {
        let _ = Client::new(self.config.clone());
    }
}

/// The panic hook waits for its event only where the process is about to
/// end: on the main thread. This test reads the events right after each
/// panic, so it runs on a thread with the name of the main thread.
/// `tests/panic_hook_wait.rs` has the other threads.
#[test]
fn global_panic_hook_default_install_precedence_opt_out_and_dedupe() {
    let main = std::thread::Builder::new()
        .name("main".to_string())
        .spawn(default_install_precedence_opt_out_and_dedupe)
        .unwrap();
    if let Err(panic) = main.join() {
        panic::resume_unwind(panic);
    }
}

fn default_install_precedence_opt_out_and_dedupe() {
    static PREVIOUS_HITS: AtomicUsize = AtomicUsize::new(0);
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        PREVIOUS_HITS.fetch_add(1, Ordering::SeqCst);
        previous(info);
    }));

    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);

    // 1. Opting out with with_panic_hook(false) before any default client does not install a hook.
    let key_opt_out = "30000000000000000000000000000000";
    let _opt_out_client = Client::new(
        Config::new()
            .with_ingest_key(key_opt_out)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    );
    let before = panic::catch_unwind(AssertUnwindSafe(|| panic!("before any default hook")));
    assert!(before.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 1);
    assert!(common::events(key_opt_out).is_empty());

    // 2. Client::new while panicking neither panics/aborts nor installs the hook.
    let key_drop = "30000000000000000000000000000004";
    let drop_outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        let _guard = CreateClientOnDrop {
            config: Config::new()
                .with_ingest_key(key_drop)
                .with_ingest_url(server.base_url()),
        };
        panic!("trigger drop while panicking");
    }));
    assert!(drop_outcome.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 2);
    let after_drop = panic::catch_unwind(AssertUnwindSafe(|| panic!("still no hook")));
    assert!(after_drop.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 3);
    assert!(common::events(key_drop).is_empty());

    // 3. Client::new installs the global panic hook by default (no install_panic_hook call).
    let key1 = "30000000000000000000000000000001";
    let client1 = Client::new(
        Config::new()
            .with_api_key("panic-api-key")
            .with_ingest_key(key1)
            .with_ingest_url(server.base_url()),
    );

    // Panic inside a bind_scope future sends one fatal event carrying the bound scope,
    // even when the scope sets a lower level.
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
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 4);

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
        "monitorio::",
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

    // 4. Job panics with the default hook on send exactly one fatal event bound to monitor + series
    //    (both string and non-string payloads).
    let job_outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        client1.job::<(), String, _>("panicking-job", || panic!("inside job boom"))
    }));
    assert!(job_outcome.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 5);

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

    let non_str = panic::catch_unwind(AssertUnwindSafe(|| {
        client1.job::<(), String, _>("any-job", || {
            panic::panic_any(42u8);
        })
    }));
    assert!(non_str.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 6);
    let any_events: Vec<_> = common::events(key1)
        .into_iter()
        .filter(|e| e["tags"]["cronitor.monitor"] == "any-job")
        .collect();
    assert_eq!(any_events.len(), 1);
    assert!(any_events[0]["tags"]["cronitor.series"].is_string());
    assert_eq!(
        any_events[0]["exception"]["values"][0]["value"],
        "job panicked"
    );

    // 5. Creating a second client with default panic_hook replaces the default hook's client
    //    without adding another hook layer.
    let key2 = "30000000000000000000000000000002";
    let client2 = Client::new(
        Config::new()
            .with_ingest_key(key2)
            .with_ingest_url(server.base_url()),
    );
    let switched = panic::catch_unwind(AssertUnwindSafe(|| panic!("for default client 2")));
    assert!(switched.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 7);
    assert_eq!(common::events(key1).len(), 3);
    let events2 = common::events(key2);
    assert_eq!(events2.len(), 1);
    assert_eq!(
        events2[0]["exception"]["values"][0]["value"],
        "for default client 2"
    );

    // 6. Creating a client with with_panic_hook(false) or while panicking does not change the hook's client.
    let _opt_out_later = Client::new(
        Config::new()
            .with_ingest_key(key_opt_out)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    );
    let still_client2 = panic::catch_unwind(AssertUnwindSafe(|| {
        let _guard = CreateClientOnDrop {
            config: Config::new()
                .with_ingest_key(key_drop)
                .with_ingest_url(server.base_url()),
        };
        panic!("still client 2");
    }));
    assert!(still_client2.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 8);
    assert!(common::events(key_opt_out).is_empty());
    assert!(common::events(key_drop).is_empty());
    assert_eq!(common::events(key2).len(), 2);

    // 7. Many Client::new calls stay idempotent (no extra hook layers).
    let client2_cfg = Config::new()
        .with_ingest_key(key2)
        .with_ingest_url(server.base_url());
    for _ in 0..200 {
        let _ = Client::new(client2_cfg.clone());
    }
    let small_stack_default = std::thread::Builder::new()
        .name("main".to_string())
        .stack_size(256 * 1024)
        .spawn(|| panic::catch_unwind(|| panic!("bounded-default-clients")).is_err())
        .unwrap()
        .join()
        .unwrap();
    assert!(small_stack_default);
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 9);
    assert_eq!(common::events(key2).len(), 3);

    // 8. Explicit install_panic_hook() wins and keeps winning over subsequent Client::new calls.
    client1.install_panic_hook();
    let _newer_default = Client::new(
        Config::new()
            .with_ingest_key(key2)
            .with_ingest_url(server.base_url()),
    );
    let explicit_wins = panic::catch_unwind(AssertUnwindSafe(|| panic!("explicit client 1 wins")));
    assert!(explicit_wins.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 10);
    assert_eq!(common::events(key1).len(), 4);
    assert_eq!(
        common::events(key1)[3]["exception"]["values"][0]["value"],
        "explicit client 1 wins"
    );
    assert_eq!(common::events(key2).len(), 3);

    // 9. Another explicit install_panic_hook() replaces the explicit client.
    client2.install_panic_hook();
    let replaced = panic::catch_unwind(AssertUnwindSafe(|| panic!("explicit client 2")));
    assert!(replaced.is_err());
    assert_eq!(PREVIOUS_HITS.load(Ordering::SeqCst), 11);
    assert_eq!(common::events(key1).len(), 4);
    assert_eq!(common::events(key2).len(), 4);
    assert_eq!(
        common::events(key2)[3]["exception"]["values"][0]["value"],
        "explicit client 2"
    );

    // 10. Re-installing after another library replaces the hook re-arms it without double-sending.
    panic::set_hook(Box::new(|_| {}));
    let uncaptured = panic::catch_unwind(AssertUnwindSafe(|| panic!("while hook replaced")));
    assert!(uncaptured.is_err());
    assert_eq!(common::events(key2).len(), 4);

    client2.install_panic_hook();
    client2.install_panic_hook();
    let rearmed = panic::catch_unwind(AssertUnwindSafe(|| panic!("after rearm")));
    assert!(rearmed.is_err());
    let events2 = common::events(key2);
    assert_eq!(events2.len(), 5);
    assert_eq!(events2[4]["exception"]["values"][0]["value"], "after rearm");

    // 11. capture_error + panic with the same text in a job sends both the handled error and the
    //     fatal panic, without Client::job adding a third event.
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

    // 12. A panic inside a captured error's Display (caught by the SDK) does not emit a fatal panic event.
    let count_before = common::events(key2).len();
    client2
        .capture_error(&PanickingDisplay, CaptureOptions::new())
        .unwrap();
    assert!(client2.flush(Duration::from_secs(5)));
    let events_after = common::events(key2);
    assert_eq!(events_after.len(), count_before + 1);
    assert_eq!(
        events_after.last().unwrap()["exception"]["values"][0]["mechanism"]["handled"],
        true
    );

    // 13. Panic inside configure_scope still snapshots the pre-closure scope.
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

    // 14. Repeated install_panic_hook keeps the hook chain bounded.
    panic::set_hook(Box::new(|_| {}));
    let key3 = "30000000000000000000000000000003";
    let client3 = Client::new(
        Config::new()
            .with_ingest_key(key3)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    );
    for _ in 0..100_000 {
        client3.install_panic_hook();
    }
    let caught = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| panic::catch_unwind(|| panic!("bounded-hook-chain")).is_err())
        .unwrap()
        .join()
        .unwrap();
    assert!(caught);
    assert!(client3.flush(Duration::from_secs(5)));
    let events3: Vec<_> = common::events(key3)
        .into_iter()
        .filter(|e| e["exception"]["values"][0]["value"] == "bounded-hook-chain")
        .collect();
    assert_eq!(events3.len(), 1);
    panic::set_hook(Box::new(|_| {}));
}
