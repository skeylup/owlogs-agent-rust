//! A `tracing` layer that turns events into Owlogs rows. Laravel Rust logs
//! through `tracing`, so registering it with `with_logging` ships the app's logs:
//!
//! ```ignore
//! Application::configure().with_logging(|logging, _| {
//!     logging.layer(owlogs_client::layer::OwlogsLayer::new(reporter).with_filter(LevelFilter::INFO));
//! })
//! ```
//!
//! Laravel's `request`, `job`, `command` and `scheduled_task` spans fill the
//! HTTP, queue and console fields. With the `laravel` feature a request and
//! the jobs it dispatches read as one trace. Errors carrying Laravel's `type` and `location` fields
//! get a stack trace in the PHP agent's layout, so errors group by frame.
//! Each of those four spans is a unit of work for [`measure`](crate::measure):
//! it has a measure of its own, and ends when its span closes.

use std::backtrace::Backtrace;
use std::fmt::{self, Write};
use std::sync::Arc;

use owlogs_protocol::LogRecord;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::{ExtensionsMut, LookupSpan};

use crate::correlation::{EXECUTIONS, Execution, is_long_running};
use crate::reporter::Reporter;
use crate::{measure, stacktrace, time};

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

/// Laravel Rust's queue target, and the warning of an attempt that will be retried.
const QUEUE_TARGET: &str = "laravel::queue";
/// The rows of `laravel::TraceJob`, completed here with the job's name.
pub(crate) const JOB_TARGET: &str = "owlogs::job";
const RETRIED_PREFIX: &str = "The job failed and will be retried: ";
/// How a `JobTimedOut` error reads.
const TIMED_OUT_TEXT: &str = "the job ran longer than its timeout";
/// The row carrying measures whose unit has no row left to complete.
const MEASURES_MESSAGE: &str = "owlogs.measures";
/// Characters of a command's, a task's or a job's name kept in its measure.
const MAX_META_NAME: usize = 200;
/// A field holding a JSON object merged into the row's context, for rows
/// whose context is not flat (`validation.failed`'s errors by field).
pub const CONTEXT_FIELD: &str = "owlogs_context";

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

/// `to_string` panics when `Display` reports an error; a log must not.
fn formatted(value: fmt::Arguments<'_>) -> Value {
    let mut text = String::new();
    match text.write_fmt(value) {
        Ok(()) => Value::from(text),
        Err(_) => Value::from("<unprintable>"),
    }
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
        self.put(field, formatted(format_args!("{value}")));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, formatted(format_args!("{value:?}")));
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

/// The `id` field of a request or a job span.
pub(crate) fn own_id(extensions: &mut ExtensionsMut<'_>) -> Option<String> {
    extensions
        .get_mut::<SpanFields>()
        .and_then(|fields| fields.0.get("id").and_then(text))
}

/// The meta of a unit's own measure, as the PHP agent sends it.
fn unit_meta(name: &str, fields: &Map<String, Value>) -> Value {
    let (key, sources): (&str, [&str; 2]) = match name {
        "command" => ("command", ["command", "name"]),
        "job" => ("job", ["job", "name"]),
        "scheduled_task" => ("task", ["task", "name"]),
        _ => return Value::Null,
    };
    let mut meta = Map::new();
    if let Some(value) = sources
        .iter()
        .find_map(|source| fields.get(*source).and_then(text))
    {
        let value: String = value.chars().take(MAX_META_NAME).collect();
        meta.insert(key.to_owned(), Value::from(value));
    }
    Value::Object(meta)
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
        let worker = span.name() == "command"
            && ["command", "name"]
                .iter()
                .filter_map(|key| visitor.fields.get(*key).and_then(text))
                .any(|command| is_long_running(&command));
        let unit = EXECUTIONS.contains(&span.name()) && !worker;
        let execution = unit.then(|| {
            let enclosing = span.scope().skip(1).find_map(|parent| {
                let extensions = parent.extensions();
                extensions
                    .get::<Execution>()
                    .map(|execution| Arc::clone(&execution.measures))
            });
            Execution::new(enclosing)
        });
        let mut extensions = span.extensions_mut();
        extensions.insert(SpanFields(visitor.fields));
        if let Some(execution) = execution {
            extensions.insert(execution);
        }
    }

    /// The end of a unit of work: its own measure, then, for the outermost
    /// one, the final list goes to the last of its rows.
    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let name = span.name();
        let mut extensions = span.extensions_mut();
        let Some(execution) = extensions.remove::<Execution>() else {
            return;
        };
        let fields = extensions
            .remove::<SpanFields>()
            .map(|fields| fields.0)
            .unwrap_or_default();
        drop(extensions);

        let duration = execution.started.elapsed();
        let entry = measure::entry(name, duration, unit_meta(name, &fields));
        let mut recorded = measure::lock(&execution.measures);
        if !execution.outermost {
            recorded.push(entry);
            recorded.add_nested(execution.span);
            return;
        }
        recorded.push_last(entry);
        // Never linked: it has no row and no measure of the application's.
        if execution.trace.is_none() {
            return;
        }
        let nested: Vec<String> = recorded.nested().cloned().collect();
        let (level, level_name) = monolog_level(&Level::INFO);
        let mut row = LogRecord {
            message: MEASURES_MESSAGE.to_owned(),
            level,
            level_name: level_name.to_owned(),
            logged_at: time::now_utc(),
            channel: Some("owlogs".to_owned()),
            trace_id: execution.trace,
            span_id: Some(execution.span),
            parent_span_id: execution.parent,
            duration_ms: i64::try_from(duration.as_millis()).ok(),
            measures: recorded.all(),
            ..LogRecord::default()
        };
        let alone = recorded.user;
        drop(recorded);
        let mut context = Map::new();
        apply_span(&mut row, &mut context, name, &fields);
        if !context.is_empty() {
            row.context = Some(Value::Object(context));
        }
        self.reporter.finish(row, nested, alone);
    }

    /// A command or a task runs inside its own context from its first poll:
    /// its jobs join it even when it logs nothing before dispatching them.
    /// (A request is named by the middleware; a job's span opens in its
    /// dispatcher's context.)
    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        if matches!(span.name(), "command" | "scheduled_task")
            && let Some(execution) = span.extensions_mut().get_mut::<Execution>()
        {
            execution.link(span.name(), None);
        }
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
                let mut extensions = span.extensions_mut();
                let id = own_id(&mut extensions);
                // The innermost execution wins: a sync job inside a request.
                if let Some(execution) = extensions.get_mut::<Execution>() {
                    execution.link(span.name(), id.as_deref());
                    record.trace_id = execution.trace.clone().or(record.trace_id.take());
                    record.span_id = Some(execution.span.clone());
                    record.parent_span_id = execution.parent.clone();
                    record.measures = measure::lock(&execution.measures).snapshot();
                }
                if let Some(SpanFields(fields)) = extensions.get_mut::<SpanFields>() {
                    apply_span(&mut record, &mut context, span.name(), fields);
                }
            }
        }

        let mut fields = visitor.fields;
        if let Some(Value::String(json)) = fields.remove(CONTEXT_FIELD)
            && let Ok(Value::Object(structured)) = serde_json::from_str::<Value>(&json)
        {
            fields.extend(structured);
        }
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
        if target == JOB_TARGET {
            // Reading the row's span above named the attempt, which is all
            // that is wanted with the job rows off.
            if context.remove("silent") == Some(Value::Bool(true)) {
                return;
            }
            let job = record.job_class.clone().unwrap_or_default();
            record.message = format!("{}: {job}", record.message);
            if let Some(error) = context.get("error").and_then(text) {
                record.message = format!("{} — {error}", record.message);
            }
        }
        let timed_out = job_signals(target, &mut record, &mut context);
        if !context.is_empty() {
            record.context = Some(Value::Object(context));
        }

        if let Some(timed_out) = timed_out {
            self.reporter.report(timed_out(&record));
        }
        self.reporter.report(record);
    }
}

type Derived = Box<dyn FnOnce(&LogRecord) -> LogRecord>;

/// Laravel Rust only warns when an attempt fails and will be retried: that
/// warning becomes `job.released_after_exception: <job>`, as in the PHP agent.
/// A timeout, retried or final, also gives `job.timed_out: <job>`.
fn job_signals(
    target: &str,
    record: &mut LogRecord,
    context: &mut Map<String, Value>,
) -> Option<Derived> {
    if record.origin.as_deref() != Some("queue") && target != QUEUE_TARGET {
        return None;
    }
    let job = context
        .get("job")
        .and_then(text)
        .or_else(|| record.job_class.clone())
        .unwrap_or_default();
    if target == QUEUE_TARGET
        && let Some(error) = record.message.strip_prefix(RETRIED_PREFIX)
    {
        context.insert("error".to_owned(), Value::from(error));
        record.message = format!("job.released_after_exception: {job}");
    }
    if !record.message.contains(TIMED_OUT_TEXT)
        && !context
            .get("error")
            .and_then(text)
            .is_some_and(|error| error.contains(TIMED_OUT_TEXT))
    {
        return None;
    }

    Some(Box::new(move |record: &LogRecord| {
        let (level, level_name) = monolog_level(&Level::ERROR);
        LogRecord {
            message: format!("job.timed_out: {job}"),
            level,
            level_name: level_name.to_owned(),
            stacktrace: None,
            frames: None,
            ..record.clone()
        }
    }))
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
            record.http_method = get("method");
            record.uri = get("path");
            record.route_name = get("route");
        }
        "job" => {
            record.origin = Some("queue".to_owned());
            // Laravel Rust names the field `job`.
            record.job_class = get("job").or_else(|| get("name"));
            record.queue_name = get("queue");
            record.connection_name = get("connection");
            record.job_attempt = fields.get("attempt").and_then(Value::as_i64);
        }
        "command" | "scheduled_task" => {
            let origin = if name == "command" { "cli" } else { "schedule" };
            record.origin = Some(origin.to_owned());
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
