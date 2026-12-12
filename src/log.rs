//! Integration with the [`log`](https://docs.rs/log) facade.
//!
//! Wraps any existing [`log::Log`] implementation so `ERROR` records are sent
//! as Monitor.io message events and `WARN`/`INFO` records are added as
//! breadcrumbs on the active [`crate::Scope`], while forwarding every record
//! to the inner logger.

use std::fmt;

use serde_json::{Map, Value};

use crate::capture::MAX_MESSAGE_LENGTH;
use crate::pii::log_text;
use crate::scope::{add_breadcrumb, Breadcrumb};
use crate::util::{display_text_bounded, in_sdk, is_sdk_target, with_in_sdk};
use crate::{Client, Level};

/// A [`log::Log`] wrapper that forwards records to an inner logger while
/// capturing `ERROR` records as Monitor.io events and `WARN`/`INFO` records as
/// breadcrumbs.
pub struct Logger {
    client: Client,
    inner: Box<dyn log::Log>,
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl Logger {
    /// Wrap `inner` so log records are also captured by `client`.
    pub fn new(client: Client, inner: impl log::Log + 'static) -> Self {
        Self {
            client,
            inner: Box::new(inner),
        }
    }

    /// Install this logger as the process-wide [`log`] logger and raise
    /// [`log::max_level`] to at least [`log::LevelFilter::Info`].
    pub fn install(self) -> Result<(), log::SetLoggerError> {
        log::set_boxed_logger(Box::new(self))?;
        if log::max_level() < log::LevelFilter::Info {
            log::set_max_level(log::LevelFilter::Info);
        }
        Ok(())
    }
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
            || (!in_sdk()
                && !is_sdk_target(metadata.target())
                && metadata.level() <= log::Level::Info)
    }

    fn log(&self, record: &log::Record<'_>) {
        let target = record.target();
        if !in_sdk() && !is_sdk_target(target) {
            with_in_sdk(|| match record.level() {
                log::Level::Error => {
                    let message = log_text(
                        display_text_bounded(record.args(), MAX_MESSAGE_LENGTH),
                        self.client.config.send_default_pii(),
                    );
                    let mut extra = Map::new();
                    if let Some(file) = record.file() {
                        let location = match record.line() {
                            Some(line) => format!("{file}:{line}"),
                            None => file.to_string(),
                        };
                        extra.insert("log.location".into(), Value::String(location));
                    }
                    self.client.capture_integration_event(
                        Level::Error,
                        Some(target),
                        Some(&message),
                        extra,
                        None,
                        false,
                    );
                }
                log::Level::Warn => {
                    add_breadcrumb(
                        Breadcrumb::new(log_text(
                            display_text_bounded(record.args(), MAX_MESSAGE_LENGTH),
                            self.client.config.send_default_pii(),
                        ))
                        .category(target)
                        .level(Level::Warning),
                    );
                }
                log::Level::Info => {
                    add_breadcrumb(
                        Breadcrumb::new(log_text(
                            display_text_bounded(record.args(), MAX_MESSAGE_LENGTH),
                            self.client.config.send_default_pii(),
                        ))
                        .category(target)
                        .level(Level::Info),
                    );
                }
                log::Level::Debug | log::Level::Trace => {}
            });
        }
        self.inner.log(record);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use log::Log;

    use super::*;
    use crate::Config;

    #[test]
    fn panicking_display_still_forwards_to_inner_logger() {
        struct RecordingInner(Arc<AtomicBool>);
        impl Log for RecordingInner {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, _: &log::Record<'_>) {
                self.0.store(true, Ordering::SeqCst);
            }
            fn flush(&self) {}
        }

        struct PanickingDisplay;
        impl fmt::Display for PanickingDisplay {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("boom");
            }
        }

        let forwarded = Arc::new(AtomicBool::new(false));
        let logger = Logger::new(
            Client::new(Config::new()),
            RecordingInner(forwarded.clone()),
        );
        logger.log(
            &log::Record::builder()
                .args(format_args!("{PanickingDisplay}"))
                .level(log::Level::Error)
                .target("app::test")
                .build(),
        );
        assert!(forwarded.load(Ordering::SeqCst));
    }
}
