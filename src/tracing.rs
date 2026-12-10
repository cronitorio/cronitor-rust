//! Integration with [`tracing`](https://docs.rs/tracing) via
//! [`tracing_subscriber::Layer`].
//!
//! By default, `ERROR` events are captured as Cronitor events and `WARN`/`INFO`
//! events are recorded as breadcrumbs on the active [`crate::Scope`].

use std::backtrace::Backtrace;
use std::error::Error as StdError;
use std::fmt;

use serde_json::{Map, Number, Value};
use tracing_core::field::{Field, Visit};
use tracing_core::{Event, Level as TracingLevel, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::capture::{debug_type_name, exception_value, Mechanism, MAX_CHAINED_ERRORS};
use crate::scope::{add_breadcrumb, Breadcrumb};
use crate::stack;
use crate::util::display_text;
use crate::{Client, Level};

const BREADCRUMB_ONLY_TARGETS: [&str; 3] = [
    "tower_http::catch_panic",
    "tower_http::trace::on_failure",
    "loco_rs::controller::middleware::catch_panic",
];

/// Create a [`CronitorLayer`] that forwards `tracing` events to `client`.
pub fn layer(client: Client) -> CronitorLayer {
    CronitorLayer::new(client)
}

/// A [`tracing_subscriber::Layer`] that captures `tracing` events as Cronitor
/// events and breadcrumbs.
#[derive(Debug, Clone)]
pub struct CronitorLayer {
    client: Client,
    event_level: TracingLevel,
    breadcrumb_level: TracingLevel,
}

impl CronitorLayer {
    /// Create a layer with default thresholds (`ERROR` for events, `INFO` for
    /// breadcrumbs).
    pub fn new(client: Client) -> Self {
        Self {
            client,
            event_level: TracingLevel::ERROR,
            breadcrumb_level: TracingLevel::INFO,
        }
    }

    /// Set the minimum severity captured as Cronitor events (default `ERROR`).
    /// Events at this level or more severe become Cronitor events.
    pub fn event_level(mut self, level: TracingLevel) -> Self {
        self.event_level = level;
        self
    }

    /// Set the minimum severity recorded as breadcrumbs (default `INFO`).
    /// Events from this level up to (but not including) the event level become
    /// breadcrumbs on the current scope.
    pub fn breadcrumb_level(mut self, level: TracingLevel) -> Self {
        self.breadcrumb_level = level;
        self
    }
}

impl<S> Layer<S> for CronitorLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        if target.starts_with("cronitor") {
            return;
        }

        let level = *meta.level();
        let breadcrumb_only = is_breadcrumb_only_target(target);
        if level <= self.event_level && !breadcrumb_only {
            self.capture_event(event);
        } else if level <= self.breadcrumb_level || (level <= self.event_level && breadcrumb_only) {
            record_breadcrumb(event);
        }
    }
}

impl CronitorLayer {
    fn capture_event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        let target = meta.target();
        let mapped_level = map_level(*meta.level());

        let mut visitor = FieldVisitor::new(true);
        event.record(&mut visitor);

        let message = visitor.take_message();
        let mut extra = visitor.fields;
        if let Some(location) = format_location(meta.file(), meta.line()) {
            extra.insert("tracing.location".into(), Value::String(location));
        }

        let exceptions = if let Some(chain) = visitor.error_chain {
            let frames = stack::tracing_frames(&Backtrace::force_capture());
            let mut frames = Some(frames);
            let mut values: Vec<Value> = chain
                .into_iter()
                .map(|(name, value)| {
                    exception_value(
                        &name,
                        None,
                        &value,
                        Mechanism::TRACING,
                        frames.take().unwrap_or_default(),
                    )
                })
                .collect();
            values.reverse();
            Some(values)
        } else if let Some(Value::String(error_msg)) = extra.remove("error.msg") {
            let exc_type = message
                .as_deref()
                .filter(|m| !m.is_empty())
                .unwrap_or("Error");
            Some(vec![exception_value(
                exc_type,
                Some(target),
                &error_msg,
                Mechanism::TRACING,
                Vec::new(),
            )])
        } else {
            None
        };

        let formatted_message = if exceptions.is_some() {
            message.as_deref()
        } else {
            Some(message.as_deref().unwrap_or_default())
        };

        self.client.capture_integration_event(
            mapped_level,
            Some(target),
            formatted_message,
            extra,
            exceptions,
        );
    }
}

fn record_breadcrumb(event: &Event<'_>) {
    let meta = event.metadata();
    let mut visitor = FieldVisitor::new(false);
    event.record(&mut visitor);

    let message = visitor.take_message().unwrap_or_default();
    let mut crumb = Breadcrumb::new(message)
        .category(meta.target())
        .level(map_level(*meta.level()));
    for (key, value) in visitor.fields {
        crumb = crumb.data(key, value);
    }
    add_breadcrumb(crumb);
}

fn is_breadcrumb_only_target(target: &str) -> bool {
    BREADCRUMB_ONLY_TARGETS.iter().any(|&prefix| {
        target == prefix
            || (target.starts_with(prefix) && target.as_bytes().get(prefix.len()) == Some(&b':'))
    })
}

fn map_level(level: TracingLevel) -> Level {
    match level {
        TracingLevel::ERROR => Level::Error,
        TracingLevel::WARN => Level::Warning,
        TracingLevel::INFO => Level::Info,
        TracingLevel::DEBUG | TracingLevel::TRACE => Level::Debug,
    }
}

fn format_location(file: Option<&str>, line: Option<u32>) -> Option<String> {
    let file = file?;
    Some(match line {
        Some(line) => format!("{file}:{line}"),
        None => file.to_string(),
    })
}

struct FieldVisitor {
    capture_error_chain: bool,
    fields: Map<String, Value>,
    error_chain: Option<Vec<(String, String)>>,
}

impl FieldVisitor {
    fn new(capture_error_chain: bool) -> Self {
        Self {
            capture_error_chain,
            fields: Map::new(),
            error_chain: None,
        }
    }

    fn take_message(&mut self) -> Option<String> {
        self.fields.remove("message").map(|v| match v {
            Value::String(s) => s,
            other => other.to_string(),
        })
    }
}

impl Visit for FieldVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        let json_val = Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(value.to_string()));
        self.fields.insert(field.name().to_string(), json_val);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), Value::Number(value.into()));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        let json_val = i64::try_from(value)
            .map(|n| Value::Number(n.into()))
            .or_else(|_| u64::try_from(value).map(|n| Value::Number(n.into())))
            .unwrap_or_else(|_| Value::String(value.to_string()));
        self.fields.insert(field.name().to_string(), json_val);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        let json_val = u64::try_from(value)
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(value.to_string()));
        self.fields.insert(field.name().to_string(), json_val);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .insert(field.name().to_string(), Value::String(value.to_string()));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn StdError + 'static)) {
        if self.capture_error_chain && field.name() == "error" && self.error_chain.is_none() {
            let mut chain = vec![(debug_type_name(value), display_text(value))];
            let mut cause = value.source();
            while let Some(err) = cause.filter(|_| chain.len() < MAX_CHAINED_ERRORS) {
                chain.push((debug_type_name(err), display_text(err)));
                cause = err.source();
            }
            self.error_chain = Some(chain);
        } else {
            self.fields
                .insert(field.name().to_string(), Value::String(display_text(value)));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.fields.insert(
            field.name().to_string(),
            Value::String(format!("{value:?}")),
        );
    }
}
