#![cfg(feature = "log")]
//! Without `send_default_pii`, e-mail and IP addresses in `log` records are
//! masked in breadcrumbs and in the events made from records.

mod common;

use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{Client, Config, Scope};

struct Silent;

impl log::Log for Silent {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        false
    }
    fn log(&self, _: &log::Record<'_>) {}
    fn flush(&self) {}
}

#[test]
fn addresses_in_log_records_are_masked_without_pii() {
    let key = "31000000000000000000000000000010";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url())
            .with_panic_hook(false),
    );
    monitorio::log::Logger::new(client.clone(), Silent)
        .install()
        .unwrap();

    monitorio::with_scope(Scope::clear, || {
        log::info!(target: "app", "user jane@mail.example from 10.0.0.7 (v1.2.3)");
        log::error!(target: "app", "cannot mail jane@mail.example at 12:34:56");
    });
    assert!(client.flush(Duration::from_secs(5)));

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["message"]["formatted"],
        "cannot mail [Filtered] at 12:34:56"
    );
    assert_eq!(
        events[0]["breadcrumbs"]["values"][0]["message"],
        "user [Filtered] from [Filtered] (v1.2.3)"
    );
}
