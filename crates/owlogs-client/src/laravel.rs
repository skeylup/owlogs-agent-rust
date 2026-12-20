//! A Laravel Rust middleware for what the tracing layer cannot see (feature
//! `laravel`):
//!
//! - a request refused by validation logs `validation.failed: <METHOD> <path>`
//!   (WARNING) with the failing fields, a few messages and counters, never the
//!   submitted values, whether it answers 422 JSON or redirects back;
//! - with `OWLOGS_MEMORY_TRACKING=true` (Linux), a request during which the
//!   process grew by more than `OWLOGS_LEAK_THRESHOLD_MB` logs
//!   `[octane.req.leak_signal]`, which Owlogs' memory tool ranks routes by.
//!
//! ```ignore
//! Application::configure().with_middleware(|middleware, _| {
//!     middleware.prepend(owlogs_client::laravel::OwlogsMiddleware::from_env());
//! })
//! ```
//!
//! The rows go through `tracing` (their context in the
//! [`CONTEXT_FIELD`](crate::layer::CONTEXT_FIELD) field): register the
//! [`OwlogsLayer`](crate::layer::OwlogsLayer).

use crate::correlation::{Execution, span_id, trace_id};
use crate::layer::JOB_TARGET;
use crate::new_batch_id;
use laravel_events::event::Event;
use laravel_http::context;
use laravel_http::errors::Handled;
use laravel_http::http::{Middleware, Next, Request, Response};
use laravel_http::validation::InvalidInput;
use laravel_queue::queue::{Attempt, Middleware as JobMiddleware, Next as JobNext};
use serde_json::{Map, Value, json};

/// Fields listed in `fields` and `errors`, at most.
pub const MAX_FIELDS: usize = 50;
/// Messages kept per field, at most.
pub const MAX_MESSAGES_PER_FIELD: usize = 2;
/// Characters kept per message, at most.
pub const MAX_MESSAGE_LENGTH: usize = 200;
const BYTES_PER_MB: u64 = 1024 * 1024;
const VALIDATION_STATUS: u16 = 422;

/// What the middleware logs, read from the `OWLOGS_*` variables by [`OwlogsMiddleware::from_env`].
#[derive(Debug, Clone)]
pub struct OwlogsMiddleware {
    /// `OWLOGS_AUTO_VALIDATION_FAILED` (true).
    pub validation_failed: bool,
    /// `OWLOGS_AUTO_VALIDATION_MESSAGES` (true): false sends the field names only.
    pub validation_messages: bool,
    /// `OWLOGS_MEMORY_TRACKING` (false): the process's memory, so requests
    /// served at the same time add up.
    pub memory_tracking: bool,
    /// `OWLOGS_AUTO_ROUTE_MATCHED` (true): one `route.matched` line per
    /// request, which puts it in its workflow whatever it logs itself.
    pub route_matched: bool,
    /// `OWLOGS_LEAK_THRESHOLD_MB` (5).
    pub leak_threshold_mb: u64,
}

impl Default for OwlogsMiddleware {
    fn default() -> Self {
        Self {
            validation_failed: true,
            validation_messages: true,
            memory_tracking: false,
            route_matched: true,
            leak_threshold_mb: 5,
        }
    }
}

impl OwlogsMiddleware {
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// Reads the settings through `var` (the environment in [`Self::from_env`]).
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let flag = |name: &str, default: bool| var(name).map_or(default, |value| is_on(&value));
        Self {
            validation_failed: flag("OWLOGS_AUTO_VALIDATION_FAILED", defaults.validation_failed),
            validation_messages: flag(
                "OWLOGS_AUTO_VALIDATION_MESSAGES",
                defaults.validation_messages,
            ),
            memory_tracking: flag("OWLOGS_MEMORY_TRACKING", defaults.memory_tracking),
            route_matched: flag("OWLOGS_AUTO_ROUTE_MATCHED", defaults.route_matched),
            leak_threshold_mb: var("OWLOGS_LEAK_THRESHOLD_MB")
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(defaults.leak_threshold_mb)
                .max(1),
        }
    }

    /// The `validation.failed` context of `invalid`.
    pub fn validation_context(&self, invalid: &InvalidInput, method: &str, path: &str) -> Value {
        let errors = invalid.errors();
        let fields: Vec<&str> = errors.keys().take(MAX_FIELDS).map(String::as_str).collect();
        let count: usize = errors.values().map(Vec::len).sum();
        let mut context = json!({
            "status": VALIDATION_STATUS,
            "method": method,
            "path": path,
            "source": "http",
            "fields": fields,
            "error_count": count,
            "error_bag": invalid.form(),
            "exception_class": "InvalidInput",
        });
        if self.validation_messages {
            let kept: Map<String, Value> = errors
                .iter()
                .take(MAX_FIELDS)
                .map(|(field, messages)| {
                    let messages: Vec<String> = messages
                        .iter()
                        .take(MAX_MESSAGES_PER_FIELD)
                        .map(|message| message.chars().take(MAX_MESSAGE_LENGTH).collect())
                        .collect();
                    (field.clone(), json!(messages))
                })
                .collect();
            // The reporter masks the messages of sensitive fields (password…).
            context["errors"] = Value::Object(kept);
        }

        context
    }

    /// The leak-signal context when the process grew past the threshold.
    pub fn leak_context(&self, start: u64, end: u64, method: &str, path: &str) -> Option<Value> {
        let delta_mb = end.saturating_sub(start) / BYTES_PER_MB;
        (delta_mb >= self.leak_threshold_mb).then(|| {
            json!({
                "delta_mb": delta_mb,
                "start_mb": start / BYTES_PER_MB,
                "end_mb": end / BYTES_PER_MB,
                "uri": path,
                "method": method,
                "worker_pid": std::process::id(),
            })
        })
    }
}

impl Middleware for OwlogsMiddleware {
    async fn handle(&self, request: Request, next: Next) -> laravel_http::Result<Response> {
        let method = request.method().to_string();
        let path = request.path().to_owned();
        let start = self.memory_tracking.then(resident_bytes).flatten();
        start_trace(request.id());
        if self.route_matched {
            tracing::info!(target: "owlogs::route", "route.matched: {method} {path}");
        }

        let response = next.run(request).await.into_http();

        if self.validation_failed
            && let Some(handled) = response.extensions().get::<Handled>()
            && let Some(invalid) = handled.error.downcast_ref::<InvalidInput>()
        {
            let context = self.validation_context(invalid, &method, &path).to_string();
            tracing::warn!(target: "owlogs::validation", owlogs_context = %context, "validation.failed: {method} {path}");
        }
        if let Some(start) = start
            && let Some(end) = resident_bytes()
            && let Some(context) = self.leak_context(start, end, &method, &path)
        {
            let delta = context["delta_mb"].clone();
            let context = context.to_string();
            tracing::warn!(target: "owlogs::memory", owlogs_context = %context, "[octane.req.leak_signal] worker retained {delta}MB after request");
        }

        Ok(Response::from_http(response))
    }
}

/// Hidden context values: Laravel Rust hands them to the jobs dispatched.
const TRACE_KEY: &str = "owlogs.trace";
const SPAN_KEY: &str = "owlogs.span";

fn is_on(value: &str) -> bool {
    !matches!(value.trim(), "false" | "0" | "off" | "no" | "")
}

/// A setting that is on unless the environment turns it off.
fn enabled(name: &str) -> bool {
    std::env::var(name).map_or(true, |value| is_on(&value))
}

/// The job middleware that does what Laravel Rust gives a package no hook
/// for: it names the attempt before `handle` runs, so that the jobs it
/// dispatches hang under it even when it logs nothing, and logs its start and
/// its end. A failed attempt is `job.exception`, a warning (an error on the
/// sync connection): the framework reports a job that fails for good as an
/// error, and Laravel Rust has no `job.failed` line to log.
///
/// ```ignore
/// #[job]
/// impl ImportStock {
///     fn middleware(&self) -> owlogs_client::laravel::TraceJob {
///         owlogs_client::laravel::TraceJob
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct TraceJob;

impl JobMiddleware for TraceJob {
    async fn handle(self, attempt: &Attempt, next: JobNext) -> laravel_http::Result<()> {
        let logs = enabled("OWLOGS_AUTO_JOBS");
        // Logged even when off the job's rows: it is what names the attempt.
        tracing::info!(target: JOB_TARGET, silent = !logs, "job.started");
        let result = next.run().await;
        if logs {
            match &result {
                Ok(()) => tracing::info!(target: JOB_TARGET, "job.completed"),
                // The worker decides after this middleware whether the attempt is
                // retried, and Attempt does not tell the tries left: a warning,
                // since a job that fails for good is reported as an ERROR by the
                // framework itself. Nothing retries a sync job: an error.
                Err(error) if attempt.connection() == "sync" => {
                    tracing::error!(target: JOB_TARGET, %error, "job.exception");
                }
                Err(error) => tracing::warn!(target: JOB_TARGET, %error, "job.exception"),
            }
        }
        result
    }
}

/// Logs `event.dispatched: <Event>` for one of the application's events,
/// Laravel Rust having no listener for all of them
/// (`OWLOGS_AUTO_EVENT_DISPATCH`).
///
/// ```ignore
/// Application::configure().with_events(|events, _| {
///     events.listen_at_dispatch(owlogs_client::laravel::log_event::<OrderPlaced>);
/// })
/// ```
pub async fn log_event<E: Send + Sync + 'static>(_: Event<E>) {
    if enabled("OWLOGS_AUTO_EVENT_DISPATCH") {
        let name = std::any::type_name::<E>();
        // A generic event's name ends with its arguments.
        let base = name.split('<').next().unwrap_or(name);
        let short = base.rsplit("::").next().unwrap_or(base);
        tracing::info!(
            // The layer leaves this crate's own target out.
            target: "owlogs::event",
            event = name,
            event_short = short,
            "event.dispatched: {short}"
        );
    }
}

/// Reads and hands down the identifiers of the workflow at hand. False outside
/// the application, where there is no context.
pub(crate) fn link(execution: &mut Execution, job: bool, own_trace: Option<&str>) -> bool {
    if context::Context::current().is_none() {
        return false;
    }
    let trace: Option<String> = context::get_hidden(TRACE_KEY);
    let dispatcher: Option<String> = context::get_hidden(SPAN_KEY);
    execution.trace = trace.or_else(|| own_trace.map(str::to_owned));
    if !job && execution.trace.is_none() {
        // A command or a task has no id of its own.
        execution.trace = Some(trace_id(&new_batch_id()));
    }
    if job {
        execution.parent = dispatcher;
    } else if let Some(started) = dispatcher {
        // The middleware already named this request's span.
        execution.span = started;
    }
    if let Some(trace) = &execution.trace {
        context::add_hidden(TRACE_KEY, trace);
    }
    context::add_hidden(SPAN_KEY, &execution.span);

    true
}

/// Starts the workflow of the request at hand, so that the jobs it dispatches
/// join it even when it logged nothing before.
fn start_trace(request_id: Option<&str>) {
    if context::Context::current().is_none() || context::get_hidden::<String>(TRACE_KEY).is_some() {
        return;
    }
    let trace = request_id.map_or_else(new_batch_id, str::to_owned);
    context::add_hidden(TRACE_KEY, trace_id(&trace));
    context::add_hidden(SPAN_KEY, span_id());
}

/// The process's resident memory, from `/proc/self/status` (Linux only).
fn resident_bytes() -> Option<u64> {
    parse_resident(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// `VmRSS:  123456 kB` → bytes.
pub fn parse_resident(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kilobytes: u64 = line.split_whitespace().next()?.parse().ok()?;

    Some(kilobytes * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid() -> InvalidInput {
        InvalidInput::new()
            .with("email", "The email field is required.")
            .with("email", "The email must be valid.")
            .with("email", "A third message is not kept.")
            .with("password", "hunter2 is too short.")
            .with("name", "é".repeat(300))
    }

    #[test]
    fn the_validation_context_lists_fields_counts_and_a_few_messages() {
        let context = OwlogsMiddleware::default().validation_context(&invalid(), "POST", "signup");

        assert_eq!(context["fields"], json!(["email", "password", "name"]));
        assert_eq!(context["error_count"], 5);
        assert_eq!(context["status"], 422);
        assert_eq!(context["error_bag"], "default");
        assert_eq!(context["errors"]["email"].as_array().map(Vec::len), Some(2));
        let name = context["errors"]["name"][0].as_str().unwrap_or_default();
        assert_eq!(name.chars().count(), MAX_MESSAGE_LENGTH);
    }

    #[test]
    fn messages_can_be_left_out_and_the_form_is_the_bag() {
        let middleware = OwlogsMiddleware {
            validation_messages: false,
            ..OwlogsMiddleware::default()
        };
        let context = middleware.validation_context(&invalid().for_form("billing"), "POST", "pay");

        assert!(context.get("errors").is_none());
        assert_eq!(context["error_bag"], "billing");
    }

    #[test]
    fn many_fields_are_capped() {
        let mut invalid = InvalidInput::new();
        for index in 0..80 {
            invalid.add(format!("field_{index}"), "Required.");
        }
        let context = OwlogsMiddleware::default().validation_context(&invalid, "POST", "form");

        assert_eq!(context["fields"].as_array().map(Vec::len), Some(MAX_FIELDS));
        assert_eq!(context["error_count"], 80);
    }

    #[test]
    fn a_leak_is_signalled_above_the_threshold_only() {
        let middleware = OwlogsMiddleware::default();
        let start = 100 * BYTES_PER_MB;

        let leak = middleware.leak_context(start, start + 6 * BYTES_PER_MB, "GET", "reports");
        assert_eq!(
            leak.map(|context| context["delta_mb"].clone()),
            Some(json!(6))
        );
        assert!(
            middleware
                .leak_context(start, start + 4 * BYTES_PER_MB, "GET", "reports")
                .is_none()
        );
        assert!(
            middleware
                .leak_context(start, start - BYTES_PER_MB, "GET", "reports")
                .is_none()
        );
    }

    #[test]
    fn settings_come_from_the_variables() {
        let middleware = OwlogsMiddleware::from_vars(|name| match name {
            "OWLOGS_AUTO_VALIDATION_FAILED" => Some("false".to_owned()),
            "OWLOGS_MEMORY_TRACKING" => Some("true".to_owned()),
            "OWLOGS_LEAK_THRESHOLD_MB" => Some("20".to_owned()),
            _ => None,
        });

        assert!(
            !middleware.validation_failed
                && middleware.validation_messages
                && middleware.memory_tracking
        );
        assert_eq!(middleware.leak_threshold_mb, 20);
        assert!(!OwlogsMiddleware::from_vars(|_| None).memory_tracking);
    }

    #[test]
    fn resident_memory_is_read_from_the_status_file() {
        assert_eq!(
            parse_resident("Name:\tapp\nVmRSS:\t  2048 kB\n"),
            Some(2048 * 1024)
        );
        assert_eq!(parse_resident("Name:\tapp\n"), None);
    }
}
