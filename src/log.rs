//! Integration with the [`log`](https://docs.rs/log) facade.
//!
//! Wraps any existing [`log::Log`] implementation so `ERROR` records are sent
//! as Cronitor message events and `WARN`/`INFO` records are added as
//! breadcrumbs on the active [`crate::Scope`], while forwarding every record
//! to the inner logger.

use std::fmt;

use serde_json::{Map, Value};

use crate::scope::{add_breadcrumb, Breadcrumb};
use crate::{Client, Level};

/// A [`log::Log`] wrapper that forwards records to an inner logger while
/// capturing `ERROR` records as Cronitor events and `WARN`/`INFO` records as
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
            || (!metadata.target().starts_with("cronitor") && metadata.level() <= log::Level::Info)
    }

    fn log(&self, record: &log::Record<'_>) {
        let target = record.target();
        if !target.starts_with("cronitor") {
            match record.level() {
                log::Level::Error => {
                    let message = record.args().to_string();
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
                    );
                }
                log::Level::Warn => {
                    add_breadcrumb(
                        Breadcrumb::new(record.args().to_string())
                            .category(target)
                            .level(Level::Warning),
                    );
                }
                log::Level::Info => {
                    add_breadcrumb(
                        Breadcrumb::new(record.args().to_string())
                            .category(target)
                            .level(Level::Info),
                    );
                }
                log::Level::Debug | log::Level::Trace => {}
            }
        }
        self.inner.log(record);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}
