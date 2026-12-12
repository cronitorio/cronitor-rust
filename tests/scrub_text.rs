//! In its own test binary: breadcrumbs and the panic hook are process-wide.
mod common;

use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::thread;
use std::time::Duration;

use httpmock::prelude::*;
use monitorio::{add_breadcrumb, Breadcrumb, CaptureOptions, Client, Config};

#[derive(Debug)]
struct Cause;

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(r#"Get "https://pay.example.com/v1?api_key=k-secret-1": EOF, ada@example.test notified"#)
    }
}

impl std::error::Error for Cause {}

#[derive(Debug)]
struct Charge(Cause);

impl fmt::Display for Charge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("charge: token=tok-secret-2 failed")
    }
}

impl std::error::Error for Charge {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[test]
fn credentials_in_error_text_messages_breadcrumbs_and_panics_are_not_sent() {
    let key = "70000000000000000000000000000001";
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_contains("/p/");
        then.status(200);
    });
    common::collect_envelopes(&server, "/e", 200);
    let client = Client::new(
        Config::new()
            .with_api_key("scrub-text-api-key")
            .with_ingest_key(key)
            .with_ingest_url(server.base_url()),
    );

    add_breadcrumb(Breadcrumb::new(
        "calling https://svc:pw-secret-5@pay.internal/charge with Bearer b-secret-6",
    ));
    client
        .capture_error(&Charge(Cause), CaptureOptions::new())
        .unwrap();
    client
        .capture_message(
            "retry with password=pw-secret-3 and Basic b-secret-4 for ada@example.test",
            CaptureOptions::new(),
        )
        .unwrap();
    let _: Result<(), String> = client.job("scrub-job", || {
        Err("job failed: secret=job-secret-8".to_string())
    });
    let caught = thread::spawn(|| {
        panic::catch_unwind(AssertUnwindSafe(|| panic!("lost session_id=s-secret-7"))).is_err()
    })
    .join()
    .unwrap();
    assert!(caught);
    assert!(client.flush(Duration::from_secs(10)));

    let envelopes = common::envelopes(key);
    assert_eq!(envelopes.len(), 4);
    // the source lines around each frame hold the literals of this file
    let sent: String = envelopes
        .iter()
        .map(|e| {
            let mut event = e.event.clone();
            let values = event["exception"]["values"].as_array_mut();
            for value in values.into_iter().flatten() {
                if let Some(frames) = value["stacktrace"]["frames"].as_array_mut() {
                    for frame in frames {
                        let frame = frame.as_object_mut().unwrap();
                        frame.remove("pre_context");
                        frame.remove("context_line");
                        frame.remove("post_context");
                    }
                }
            }
            event.to_string()
        })
        .collect();
    for i in 1..=8 {
        assert!(
            !sent.contains(&format!("secret-{i}")),
            "secret-{i} was sent: {sent}"
        );
    }
    assert!(sent.contains("[Filtered]"));
    // the scrubber looks for credentials, not for personal data
    assert!(sent.contains("ada@example.test"));
    let error = &envelopes[0].event;
    assert_eq!(
        error["exception"]["values"][1]["value"],
        "charge: token=[Filtered] failed"
    );
    assert_eq!(
        error["breadcrumbs"]["values"][0]["message"],
        "calling https://[Filtered]@pay.internal/charge with Bearer [Filtered]"
    );
}
