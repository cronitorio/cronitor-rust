#![cfg(feature = "log")]

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config, Level, Scope};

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
    monitorio::log::Logger::new(client.clone(), inner)
        .install()
        .expect("install logger");
    assert!(log::max_level() >= log::LevelFilter::Info);

    monitorio::with_scope(Scope::clear, || {
        log::info!(target: "app::billing", "loaded invoice {}", 7);
        log::warn!(target: "app::billing", "retrying gateway");
        log::error!(target: "monitorio::ingest", "internal sdk warning");
        log::error!(target: "cronitor::ingest", "legacy internal sdk warning");
        log::error!(target: "cronitor_worker::jobs", "user crate failure");
        log::error!(target: "app::billing", "charge failed: {}", "declined");
    });

    assert!(client.flush(FLUSH));

    let recorded = forwarded.lock().unwrap();
    assert!(recorded
        .iter()
        .any(|(lvl, target, msg)| *lvl == log::Level::Error
            && target == "monitorio::ingest"
            && msg == "internal sdk warning"));
    assert!(recorded
        .iter()
        .any(|(lvl, target, msg)| *lvl == log::Level::Error
            && target == "app::billing"
            && msg == "charge failed: declined"));
    drop(recorded);

    let events = common::events(key);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["logger"], "cronitor_worker::jobs");
    assert_eq!(events[0]["message"]["formatted"], "user crate failure");

    let ev = &events[1];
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

    // Transport-thread logs (e.g. rustls warnings) are forwarded to the inner
    // logger but never recorded as process-scope breadcrumbs.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(&[
                0x16, 0x03, 0x03, 0x00, 0x07, 0x0b, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
            ]);
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    monitorio::configure_scope(Scope::clear);
    let bad_tls_client = Client::new(
        Config::new()
            .with_ingest_key("31000000000000000000000000000002")
            .with_ingest_url(format!("https://127.0.0.1:{bad_port}")),
    );
    bad_tls_client.capture_message("trigger tls warning", CaptureOptions::new());
    // The event is not delivered, so `flush` reports it lost.
    assert!(!bad_tls_client.flush(FLUSH));

    let probe_key = "31000000000000000000000000000003";
    let probe = Client::new(
        Config::new()
            .with_ingest_key(probe_key)
            .with_ingest_url(server.base_url()),
    );
    probe.capture_message(
        "after tls failure",
        CaptureOptions::new().level(Level::Info),
    );
    assert!(probe.flush(FLUSH));
    let probe_events = common::events(probe_key);
    assert_eq!(probe_events.len(), 1);
    assert!(
        probe_events[0].get("breadcrumbs").is_none(),
        "ingest-thread logs leaked into breadcrumbs: {}",
        probe_events[0]["breadcrumbs"]
    );
    assert!(forwarded
        .lock()
        .unwrap()
        .iter()
        .any(|(_, target, _)| target.starts_with("rustls")));
}
