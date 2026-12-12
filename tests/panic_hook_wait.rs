//! In its own test binary: the global panic hook is process-wide state.
mod common;

use std::panic::{self, AssertUnwindSafe};
use std::thread;
use std::time::{Duration, Instant};

use httpmock::prelude::*;
use monitorio::{Client, Config};

/// How long the ingest host of this test takes to answer.
const SLOW: Duration = Duration::from_millis(1200);

#[test]
fn the_panic_hook_does_not_hold_a_thread_that_goes_on_after_the_panic() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes_slowly(&server, "/e", SLOW);
    let key = "40000000000000000000000000000001";
    let client = Client::new(
        Config::new()
            .with_api_key("panic-wait-api-key")
            .with_ingest_key(key)
            .with_ingest_url(server.base_url()),
    );

    // The bound is well under SLOW, not near zero: the first panic of a
    // process walks the stack, which takes hundreds of milliseconds in a
    // debug build under a tracer.
    // 1. A panic on a worker thread that something catches, as a server
    //    does for a request. The thread has more work to do, so the hook
    //    hands the event to the sending thread and returns.
    let held = thread::spawn(|| {
        let started = Instant::now();
        let caught = panic::catch_unwind(AssertUnwindSafe(|| panic!("request failed")));
        assert!(caught.is_err());
        started.elapsed()
    })
    .join()
    .unwrap();
    assert!(
        held < Duration::from_millis(900),
        "the panicking thread was held for {held:?}"
    );
    // the event is not lost: it arrives when the host answers
    assert!(client.flush(Duration::from_secs(10)));
    let events = common::events(key);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["exception"]["values"][0]["value"],
        "request failed"
    );

    // 2. A panic inside a job. The job wrapper waits for the event after
    //    its `fail` ping, as it does without the hook, so the event is not
    //    lost when the process ends right after the job.
    let job = client.clone();
    let waited = thread::spawn(move || {
        let started = Instant::now();
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            job.job::<(), String, _>("slow-ingest-job", || panic!("job failed"))
        }));
        assert!(outcome.is_err());
        started.elapsed()
    })
    .join()
    .unwrap();
    let events = common::events(key);
    assert_eq!(events.len(), 2, "the job waited for its event");
    assert_eq!(events[1]["tags"]["cronitor.monitor"], "slow-ingest-job");
    assert_eq!(
        events[1]["exception"]["values"][0]["mechanism"]["type"],
        "panic"
    );
    assert!(waited >= SLOW, "{waited:?}");
    assert!(waited < Duration::from_millis(3500), "{waited:?}");
}
