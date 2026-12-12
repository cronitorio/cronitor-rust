//! In its own test binary: replacing the panic hook races with other tests.
mod common;

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

use httpmock::prelude::*;
use monitorio::{Client, Config};

#[test]
fn a_panic_hook_installed_earlier_still_runs() {
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("seen by the earlier hook") {
            SEEN.fetch_add(1, Ordering::SeqCst);
        }
        previous(info);
    }));
    let key = "1000000000000000000000000000000a";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    let config = Config::new()
        .with_api_key("hook-api-key")
        .with_ingest_key(key)
        .with_ingest_url(server.base_url());
    let client = Client::new(config);

    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        client.job::<(), String, _>("hooked-job", || panic!("seen by the earlier hook"))
    }));
    assert!(outcome.is_err());
    assert_eq!(SEEN.load(Ordering::SeqCst), 1);
    assert_eq!(common::events(key).len(), 1);
}
