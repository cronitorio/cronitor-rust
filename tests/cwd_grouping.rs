//! In its own test binary: it changes the working directory of the process.
mod common;

use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{CaptureOptions, Client, Config};
use serde_json::Value;

#[derive(Debug)]
struct ImportFailed;

impl std::fmt::Display for ImportFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("import failed")
    }
}

impl std::error::Error for ImportFailed {}

#[inline(never)]
fn report(client: &Client) {
    client.capture_error(&ImportFailed, CaptureOptions::new());
}

/// What Monitor.io hashes for an exception with a stack (`stack_parts` in the
/// server's grouping): the location and the function of each in-app frame.
/// The location is the frame's `module`, or else its `filename`.
fn grouping_parts(event: &Value) -> Vec<(String, String)> {
    let frames = event["exception"]["values"][0]["stacktrace"]["frames"]
        .as_array()
        .expect("the event has a stack");
    frames
        .iter()
        .filter(|frame| frame["in_app"] == true)
        .map(|frame| {
            let location = frame["module"].as_str().or(frame["filename"].as_str());
            (
                location.unwrap_or_default().to_string(),
                frame["function"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

#[test]
fn an_error_has_the_same_grouping_parts_from_every_working_directory() {
    let key = "20000000000000000000000000000001";
    let server = MockServer::start();
    common::collect_envelopes(&server, "/e", 200);
    let config = Config::new()
        .with_ingest_key(key)
        .with_ingest_url(server.base_url());
    let client = Client::new(config);

    let crate_root = std::env::current_dir().unwrap();
    let filesystem_root = crate_root.ancestors().last().unwrap().to_path_buf();
    let directories = [
        crate_root.clone(),
        crate_root.join("tests"),
        filesystem_root,
    ];
    for directory in &directories {
        std::env::set_current_dir(directory).unwrap();
        report(&client);
        assert!(client.flush(Duration::from_secs(5)));
    }
    std::env::set_current_dir(&crate_root).unwrap();

    let events = common::events(key);
    assert_eq!(events.len(), directories.len());
    let parts = grouping_parts(&events[0]);
    // With line tables only, a function has a name without a path and so no
    // module: the location is the file, which must not depend on the
    // directory either.
    let location = match common::build() {
        common::Build::Lines => "tests/cwd_grouping.rs",
        common::Build::Debug | common::Build::Bare => "cwd_grouping",
    };
    assert!(
        parts
            .iter()
            .any(|(at, function)| at == location && function.contains("report")),
        "the caller is in-app at {location}: {parts:?}"
    );
    for (event, directory) in events.iter().zip(&directories) {
        assert_eq!(grouping_parts(event), parts, "from {directory:?}");
        let frames = event["exception"]["values"][0]["stacktrace"]["frames"]
            .as_array()
            .unwrap();
        for frame in frames {
            let function = frame["function"].as_str().unwrap();
            assert_eq!(
                frame.get("module").is_some(),
                function.contains("::"),
                "a frame with a Rust path has a module: {frame}"
            );
        }
    }
    let filenames = |event: &Value| -> Vec<Value> {
        event["exception"]["values"][0]["stacktrace"]["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| frame["filename"].clone())
            .collect()
    };
    for event in &events {
        assert_eq!(filenames(event), filenames(&events[0]));
    }
}
