//! A `tracing` layer that turns events into Owlogs rows. Laravel Rust logs
//! through `tracing`, so registering it with `with_logging` ships the app's logs:
//!
//! ```ignore
//! Application::configure().with_logging(|logging, _| {
//!     logging.layer(owlogs_client::layer::OwlogsLayer::new(reporter).with_filter(LevelFilter::INFO));
//! })
//! ```
//!
//! Laravel's `request`, `job` and `command` spans fill the HTTP, queue and
//! console fields; the request id becomes the trace id so a request's logs
//! read as one trace. Errors carrying Laravel's `type` and `location` fields
//! get a stack trace in the PHP agent's layout, so errors group by frame.

use std::backtrace::Backtrace;
use std::fmt;

use owlogs_protocol::LogRecord;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::reporter::Reporter;
use crate::{stacktrace, time};

/// Targets never shipped: the client itself and its HTTP stack (a send would
/// log, which would send, …).
const IGNORED_TARGETS: [&str; 7] = [
    "owlogs_client",
    "reqwest",
    "hyper",
    "hyper_util",
    "h2",
    "rustls",
    "tower",
];

pub struct OwlogsLayer {
    reporter: Reporter,
    capture_backtraces: bool,
}

impl OwlogsLayer {
    pub fn new(reporter: Reporter) -> Self {
        Self {
            reporter,
            capture_backtraces: true,
        }
    }

    /// Error rows get a `Backtrace` when `RUST_LIB_BACKTRACE` or `RUST_BACKTRACE`
    /// enables it; turn it off to skip the capture entirely.
    pub fn capture_backtraces(mut self, enabled: bool) -> Self {
        self.capture_backtraces = enabled;
        self
    }
}

/// Fields of a span, kept in its extensions.
struct SpanFields(Map<String, Value>);

#[derive(Default)]
struct JsonVisitor {
    message: Option<String>,
    fields: Map<String, Value>,
}

impl JsonVisitor {
    fn put(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = Some(match value {
                Value::String(text) => text,
                other => other.to_string(),
            });
        } else {
            self.fields.insert(field.name().to_owned(), value);
        }
    }
}

impl Visit for JsonVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, Value::from(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, Value::from(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, Value::from(value));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field, Value::from(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, Value::from(value));
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.put(field, Value::from(value.to_string()));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, Value::from(format!("{value:?}")));
    }
}

/// Monolog levels, as the PHP agent sends them.
pub fn monolog_level(level: &Level) -> (i32, &'static str) {
    match *level {
        Level::ERROR => (400, "ERROR"),
        Level::WARN => (300, "WARNING"),
        Level::INFO => (200, "INFO"),
        _ => (100, "DEBUG"),
    }
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

impl<S> Layer<S> for OwlogsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut visitor = JsonVisitor::default();
        attrs.record(&mut visitor);
        span.extensions_mut().insert(SpanFields(visitor.fields));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut visitor = JsonVisitor::default();
        values.record(&mut visitor);
        let mut extensions = span.extensions_mut();
        if let Some(fields) = extensions.get_mut::<SpanFields>() {
            fields.0.extend(visitor.fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let target = metadata.target();
        if IGNORED_TARGETS
            .iter()
            .any(|ignored| target == *ignored || target.starts_with(&format!("{ignored}::")))
        {
            return;
        }

        let mut visitor = JsonVisitor::default();
        event.record(&mut visitor);
        let (level, level_name) = monolog_level(metadata.level());

        let mut record = LogRecord {
            message: visitor.message.take().unwrap_or_default(),
            level,
            level_name: level_name.to_owned(),
            logged_at: time::now_utc(),
            channel: Some(target.to_owned()),
            caller_file: metadata.file().map(str::to_owned),
            caller_line: metadata.line().map(i64::from),
            caller_method: metadata.module_path().map(str::to_owned),
            ..LogRecord::default()
        };

        let mut context = Map::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                let extensions = span.extensions();
                let Some(SpanFields(fields)) = extensions.get::<SpanFields>() else {
                    continue;
                };
                apply_span(&mut record, &mut context, span.name(), fields);
            }
        }

        let mut fields = visitor.fields;
        if let Some(trace_id) = fields.remove("trace_id").as_ref().and_then(text) {
            record.trace_id = Some(trace_id);
        }
        if let Some(span_id) = fields.remove("span_id").as_ref().and_then(text) {
            record.span_id = Some(span_id);
        }
        if let Some(user) = fields
            .remove("user_id")
            .or_else(|| fields.remove("user.id"))
        {
            record.user_id = Some(user);
        }

        if *metadata.level() == Level::ERROR {
            let error_type = fields.get("type").and_then(text);
            let location = fields.get("location").and_then(text);
            let origin = location.as_deref().and_then(stacktrace::split_location);
            let frames = if self.capture_backtraces {
                stacktrace::backtrace_frames(&Backtrace::capture())
            } else {
                Vec::new()
            };
            if error_type.is_some() || origin.is_some() || !frames.is_empty() {
                let class = error_type.unwrap_or_else(|| "Error".to_owned());
                record.stacktrace =
                    Some(stacktrace::format(&class, &record.message, origin, &frames));
                if !frames.is_empty() {
                    record.frames = Some(frames);
                }
            }
        }

        context.extend(fields);
        if !context.is_empty() {
            record.context = Some(Value::Object(context));
        }

        self.reporter.report(record);
    }
}

/// Maps Laravel Rust's spans to the row's dedicated columns.
fn apply_span(
    record: &mut LogRecord,
    context: &mut Map<String, Value>,
    name: &str,
    fields: &Map<String, Value>,
) {
    let get = |key: &str| fields.get(key).and_then(text);
    match name {
        "request" => {
            record.origin = Some("http".to_owned());
            record.trace_id = get("id").or(record.trace_id.take());
            record.http_method = get("method");
            record.uri = get("path");
            record.route_name = get("route");
        }
        "job" => {
            record.origin = Some("queue".to_owned());
            record.trace_id = get("id").or(record.trace_id.take());
            record.job_class = get("name");
            record.queue_name = get("queue");
            record.connection_name = get("connection");
            record.job_attempt = fields.get("attempt").and_then(Value::as_i64);
        }
        "command" | "scheduled_task" => {
            record.origin = Some("cli".to_owned());
            for (key, value) in fields {
                context.insert(format!("{name}.{key}"), value.clone());
            }
        }
        _ => {
            for key in ["trace_id", "span_id"] {
                if let Some(value) = get(key) {
                    if key == "trace_id" {
                        record.trace_id = Some(value);
                    } else {
                        record.span_id = Some(value);
                    }
                }
            }
        }
    }
}
