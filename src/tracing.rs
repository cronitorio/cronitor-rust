//! Integration with [`tracing`](https://docs.rs/tracing) via
//! [`tracing_subscriber::Layer`].
//!
//! By default, `ERROR` events are captured as Monitor.io events and `WARN`/`INFO`
//! events are recorded as breadcrumbs on the active [`crate::Scope`].

use std::error::Error as StdError;
use std::fmt;

use serde_json::{Map, Number, Value};
use tracing_core::field::{Field, Visit};
use tracing_core::{Event, Level as TracingLevel, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::capture::{
    debug_type_name, exception_value, Mechanism, MAX_CHAINED_ERRORS, MAX_MESSAGE_LENGTH,
};
use crate::pii::{log_field, log_text};
use crate::scope::{add_breadcrumb, Breadcrumb};
use crate::util::{
    debug_text_bounded, display_text_bounded, in_sdk, is_sdk_target, truncate_bytes_with_ellipsis,
    with_in_sdk, MAX_LOG_FIELD_BYTES,
};
use crate::{Client, Level};

const MAX_TRACING_FIELDS: usize = 50;

const BREADCRUMB_ONLY_TARGETS: [&str; 3] = [
    "tower_http::catch_panic",
    "tower_http::trace::on_failure",
    "loco_rs::controller::middleware::catch_panic",
];

/// Create a [`MonitorioLayer`] that forwards `tracing` events to `client`.
pub fn layer(client: Client) -> MonitorioLayer {
    MonitorioLayer::new(client)
}

/// A [`tracing_subscriber::Layer`] that captures `tracing` events as Monitor.io
/// events and breadcrumbs.
#[derive(Debug, Clone)]
pub struct MonitorioLayer {
    client: Client,
    event_level: TracingLevel,
    breadcrumb_level: TracingLevel,
}

impl MonitorioLayer {
    /// Create a layer with default thresholds (`ERROR` for events, `INFO` for
    /// breadcrumbs).
    pub fn new(client: Client) -> Self {
        Self {
            client,
            event_level: TracingLevel::ERROR,
            breadcrumb_level: TracingLevel::INFO,
        }
    }

    /// Set the minimum severity captured as Monitor.io events (default `ERROR`).
    /// Events at this level or more severe become Monitor.io events.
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

impl<S> Layer<S> for MonitorioLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if in_sdk() {
            return;
        }
        let meta = event.metadata();
        // A record of the `log` bridge has the target `log`; its own target
        // is in the field `log.target`.
        let origin = Origin::of(event);
        let target = origin.target.as_deref().unwrap_or(meta.target());
        if is_sdk_target(target) {
            return;
        }

        let level = *meta.level();
        let breadcrumb_only = is_breadcrumb_only_target(target) || origin.follows_a_panic;
        with_in_sdk(|| {
            if level <= self.event_level && !breadcrumb_only {
                self.capture_event(event, target, &origin);
            } else if level <= self.breadcrumb_level
                || (level <= self.event_level && breadcrumb_only)
            {
                record_breadcrumb(event, target, self.client.config.send_default_pii());
            }
        });
    }
}

impl MonitorioLayer {
    fn capture_event(&self, event: &Event<'_>, target: &str, origin: &Origin) {
        let meta = event.metadata();
        let mapped_level = map_level(*meta.level());

        let mut visitor = FieldVisitor::new(true);
        event.record(&mut visitor);

        let send_default_pii = self.client.config.send_default_pii();
        let message = visitor
            .take_message()
            .map(|message| log_text(message, send_default_pii));
        let mut extra = visitor.fields;
        let (file, line) = match &origin.target {
            Some(_) => (origin.file.as_deref(), origin.line),
            None => (meta.file(), meta.line()),
        };
        if let Some(location) = format_location(file, line) {
            extra.insert("tracing.location".into(), Value::String(location));
        }

        // the stack of an error chain goes to the error itself, the newest value
        let tracing_stack = visitor.error_chain.is_some();
        let exceptions = if let Some(chain) = visitor.error_chain {
            let mut values: Vec<Value> = chain
                .into_iter()
                .map(|(name, value)| exception_value(&name, None, &value, Mechanism::TRACING))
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
            tracing_stack,
        );
    }
}

fn record_breadcrumb(event: &Event<'_>, target: &str, send_default_pii: bool) {
    let meta = event.metadata();
    let mut visitor = FieldVisitor::new(false);
    event.record(&mut visitor);

    let message = visitor.take_message().unwrap_or_default();
    let mut crumb = Breadcrumb::new(log_text(message, send_default_pii))
        .category(target)
        .level(map_level(*meta.level()));
    for (key, value) in visitor.fields {
        let value = log_field(&key, value, send_default_pii);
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

/// The fields that the `log` bridge (`tracing-log`) adds to a `log` record.
/// It also says whether the event is Loco's `controller_error` line for the
/// `InternalServerError` that Loco's `catch_panic` makes of a panic: the
/// panic hook already reported that panic.
#[derive(Default)]
struct Origin {
    target: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    follows_a_panic: bool,
}

impl Origin {
    fn of(event: &Event<'_>) -> Self {
        let mut origin = Self::default();
        if matches!(event.metadata().target(), "log" | "loco_rs::controller") {
            event.record(&mut origin);
        }
        origin
    }
}

impl Visit for Origin {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "log.target" => self.target = Some(value.to_string()),
            "log.file" => self.file = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "log.line" {
            self.line = u32::try_from(value).ok();
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "error.details" {
            self.follows_a_panic = debug_text_bounded(value, 64) == "InternalServerError";
        }
    }
}

/// True for the fields of the `log` bridge, which say where a record was
/// logged, not what happened.
fn is_bridge_field(name: &str) -> bool {
    matches!(
        name,
        "log.target" | "log.module_path" | "log.file" | "log.line"
    )
}

struct FieldVisitor {
    capture_error_chain: bool,
    message: Option<String>,
    fields: Map<String, Value>,
    error_chain: Option<Vec<(String, String)>>,
}

impl FieldVisitor {
    fn new(capture_error_chain: bool) -> Self {
        Self {
            capture_error_chain,
            message: None,
            fields: Map::new(),
            error_chain: None,
        }
    }

    fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }

    fn field_limit(name: &str) -> usize {
        if name == "message" {
            MAX_MESSAGE_LENGTH
        } else {
            MAX_LOG_FIELD_BYTES
        }
    }

    fn can_record(&self, name: &str) -> bool {
        if is_bridge_field(name) {
            return false;
        }
        name == "message"
            || (self.capture_error_chain && name == "error.msg")
            || self.fields.len() < MAX_TRACING_FIELDS
            || self.fields.contains_key(name)
    }

    fn insert_field(&mut self, name: &str, value: Value) {
        if name == "message" {
            self.message = Some(match value {
                Value::String(s) => s,
                other => other.to_string(),
            });
            return;
        }
        if self.can_record(name) {
            self.fields.insert(name.to_string(), value);
        }
    }
}

impl Visit for FieldVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if !self.can_record(field.name()) {
            return;
        }
        let json_val = Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(value.to_string()));
        self.insert_field(field.name(), json_val);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if !self.can_record(field.name()) {
            return;
        }
        self.insert_field(field.name(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if !self.can_record(field.name()) {
            return;
        }
        self.insert_field(field.name(), Value::Number(value.into()));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        if !self.can_record(field.name()) {
            return;
        }
        let json_val = i64::try_from(value)
            .map(|n| Value::Number(n.into()))
            .or_else(|_| u64::try_from(value).map(|n| Value::Number(n.into())))
            .unwrap_or_else(|_| Value::String(value.to_string()));
        self.insert_field(field.name(), json_val);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        if !self.can_record(field.name()) {
            return;
        }
        let json_val = u64::try_from(value)
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(value.to_string()));
        self.insert_field(field.name(), json_val);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if !self.can_record(field.name()) {
            return;
        }
        self.insert_field(field.name(), Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if !self.can_record(field.name()) {
            return;
        }
        let text = truncate_bytes_with_ellipsis(value, Self::field_limit(field.name()));
        self.insert_field(field.name(), Value::String(text));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn StdError + 'static)) {
        if self.capture_error_chain && field.name() == "error" && self.error_chain.is_none() {
            let mut chain = vec![(
                debug_type_name(value),
                display_text_bounded(value, MAX_LOG_FIELD_BYTES),
            )];
            let mut cause = value.source();
            while let Some(err) = cause.filter(|_| chain.len() < MAX_CHAINED_ERRORS) {
                chain.push((
                    debug_type_name(err),
                    display_text_bounded(err, MAX_LOG_FIELD_BYTES),
                ));
                cause = err.source();
            }
            self.error_chain = Some(chain);
        } else if self.can_record(field.name()) {
            let text = display_text_bounded(value, Self::field_limit(field.name()));
            self.insert_field(field.name(), Value::String(text));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if !self.can_record(field.name()) {
            return;
        }
        let text = debug_text_bounded(value, Self::field_limit(field.name()));
        self.insert_field(field.name(), Value::String(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_visitor_caps_field_count_while_preserving_message() {
        let mut visitor = FieldVisitor::new(true);
        for i in 0..70 {
            visitor.insert_field(&format!("f{i}"), Value::Number(i.into()));
        }
        visitor.insert_field("message", Value::String("kept".to_string()));
        assert_eq!(visitor.fields.len(), MAX_TRACING_FIELDS);
        assert_eq!(visitor.take_message().as_deref(), Some("kept"));
    }
}
