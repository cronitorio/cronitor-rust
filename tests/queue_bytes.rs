//! In its own test binary: breadcrumbs are process-wide.
mod common;

use std::time::Duration;

use cronitor::{add_breadcrumb, Breadcrumb, CaptureOptions, Client, Config};
use httpmock::prelude::*;

#[test]
fn the_queue_holds_about_20_mb_of_events_not_1000_events_of_any_size() {
    let key = "60000000000000000000000000000001";
    let server = MockServer::start();
    // a host that takes its time: everything captured meanwhile waits in the queue
    common::collect_envelopes_slowly(&server, "/e", Duration::from_secs(3));
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    );
    // breadcrumbs of 4000 characters each: every event is a few hundred KB
    for i in 0..100 {
        add_breadcrumb(Breadcrumb::new(format!("{i:03} {}", "b".repeat(4000))));
    }

    let queued = (0..300)
        .filter(|i| {
            client
                .capture_message(&format!("message {i}"), CaptureOptions::new())
                .is_some()
        })
        .count();
    // 20 MB of events of 200 to 400 KB: at most about 100, and some
    assert!(queued >= 20, "{queued} queued");
    assert!(queued <= 110, "{queued} of 300 queued");
}
