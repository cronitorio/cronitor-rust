#![cfg(feature = "log")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cronitor::{Client, Config, Scope};
use httpmock::prelude::*;

const FLUSH: Duration = Duration::from_secs(5);

struct InnerRecorder {
    lines: Arc<Mutex<Vec<(log::Level, String, String)>>>,
}

impl log::Log for InnerRecorder {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        self.lines.lock().unwrap().push((
            record.level(),
            record.target().to_string(),
            record.args().to_string(),
        ));
    }

    fn flush(&self) {}
}

#[test]
fn log_logger_captures_errors_adds_breadcrumbs_forwards_and_skips_cronitor() {
    let key = "31000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_ingest_key(key)
            .with_ingest_url(server.base_url()),
    );

    let forwarded = Arc::new(Mutex::new(Vec::new()));
    let inner = InnerRecorder {
        lines: forwarded.clone(),
    };

    log::set_max_level(log::LevelFilter::Off);
    cronitor::log::Logger::new(client.clone(), inner)
        .install()
        .expect("install logger");
    assert!(log::max_level() >= log::LevelFilter::Info);

    cronitor::with_scope(Scope::clear, || {
        log::info!(target: "app::billing", "loaded invoice {}", 7);
        log::warn!(target: "app::billing", "retrying gateway");
        log::error!(target: "cronitor::ingest", "internal sdk warning");
        log::error!(target: "app::billing", "charge failed: {}", "declined");
    });

    assert!(client.flush(FLUSH));

    let recorded = forwarded.lock().unwrap();
    assert!(recorded
        .iter()
        .any(|(lvl, target, msg)| *lvl == log::Level::Error
            && target == "cronitor::ingest"
            && msg == "internal sdk warning"));
    assert!(recorded
        .iter()
        .any(|(lvl, target, msg)| *lvl == log::Level::Error
            && target == "app::billing"
            && msg == "charge failed: declined"));

    let events = common::events(key);
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev["level"], "error");
    assert_eq!(ev["logger"], "app::billing");
    assert_eq!(ev["message"]["formatted"], "charge failed: declined");
    let loc = ev["extra"]["log.location"].as_str().unwrap();
    assert!(
        loc.contains("log_integration.rs:"),
        "unexpected log.location: {loc}"
    );

    let crumbs = ev["breadcrumbs"]["values"].as_array().unwrap();
    assert_eq!(crumbs.len(), 2);
    assert_eq!(crumbs[0]["category"], "app::billing");
    assert_eq!(crumbs[0]["level"], "info");
    assert_eq!(crumbs[0]["message"], "loaded invoice 7");
    assert_eq!(crumbs[1]["category"], "app::billing");
    assert_eq!(crumbs[1]["level"], "warning");
    assert_eq!(crumbs[1]["message"], "retrying gateway");
}
