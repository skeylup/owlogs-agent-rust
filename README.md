# owlogs-agent-rust

Send the logs of a Rust application to [Owlogs](https://www.owlogs.com).

| Crate | Role |
|---|---|
| `owlogs-client` | Background sender, `tracing` layer and `owlogs` command line tool |
| `owlogs-protocol` | Wire format of the ingest API: types, limits, validation |

## Use it

Requires Rust 1.99 or later.

Not on crates.io yet, so depend on the repository:

```toml
[dependencies]
owlogs-client = { git = "https://github.com/skeylup/owlogs-agent-rust", tag = "v0.1.0" }
tracing-subscriber = "0.3"
```

```sh
OWLOGS_API_KEY=your-key
OWLOGS_INGEST_URL=https://www.owlogs.com/api/owlogs/ingest
```

```rust,ignore
use owlogs_client::{Reporter, layer::OwlogsLayer};
use tracing_subscriber::prelude::*;

// Inside a Tokio runtime. `None` when disabled or not configured.
if let Some(reporter) = Reporter::from_env() {
    tracing_subscriber::registry()
        .with(OwlogsLayer::new(reporter.clone()))
        .init();
}
```

Call `reporter.flush(timeout)` before the process exits.

### Laravel Rust

With the `laravel` feature, `owlogs_client::laravel::OwlogsMiddleware` logs what the layer cannot see:

```toml
owlogs-client = { git = "https://github.com/skeylup/owlogs-agent-rust", tag = "v0.1.0", features = ["laravel"] }
```

```rust,ignore
Application::configure().with_middleware(|middleware, _| {
    middleware.prepend(owlogs_client::laravel::OwlogsMiddleware::from_env());
})
```

- `route.matched: <METHOD> <path>` (INFO) for every request (`OWLOGS_AUTO_ROUTE_MATCHED`, `true`).
- `validation.failed: <METHOD> <path>` (WARNING) for a request refused by validation, 422 JSON or redirect back: the failing fields, up to 2 messages per field (200 characters, those of sensitive fields masked) and counters, never the submitted values (`OWLOGS_AUTO_VALIDATION_FAILED`, `OWLOGS_AUTO_VALIDATION_MESSAGES`, both `true`).
- `OWLOGS_AUTO_JOBS` and `OWLOGS_AUTO_EVENT_DISPATCH` (`true`) turn off the rows of `TraceJob` and `log_event`.
- With `OWLOGS_MEMORY_TRACKING=true` (Linux), `[octane.req.leak_signal]` when the process grew by more than `OWLOGS_LEAK_THRESHOLD_MB` (5) during a request. Off by default: requests served at the same time add up.

#### One workflow

Owlogs groups everything one request, command or scheduled task causes (events, sync and queued jobs, the jobs those dispatch) into one workflow: the rows share a `trace_id`, each execution has its own `span_id` and names its dispatcher in `parent_span_id`. With `OwlogsMiddleware`, the trace travels in Laravel's hidden context: requests, commands, scheduled tasks and jobs join on their own (workers and `serve` are no workflow).

Laravel Rust tells packages less than Laravel (PHP) does, so **two things are yours to add**:

```rust,ignore
use owlogs_client::laravel::{TraceJob, log_event};

// 1. On each job.
#[job]
impl ImportStock {
    fn middleware(&self) -> TraceJob {
        TraceJob
    }

    async fn handle(self) -> laravel::Result<()> { /* … */ }
}

// 2. For each event to see in the workflow.
Application::configure().with_events(|events, _| {
    events.listen_at_dispatch(log_event::<OrderPlaced>);
})
```

| | Automatic | With the line above |
|---|---|---|
| Logs of a job join the workflow | yes | |
| A job dispatched by a job hangs under it | only if the first one logged something before dispatching, else one level too high | `TraceJob`: always |
| `job.started`, `job.completed`, `job.exception` | none | `TraceJob` |
| `event.dispatched: <Event>` | none | `log_event` (the event's name, not its fields) |

A job that has other middleware lists them together, `TraceJob` first, as a tuple: `(TraceJob, TheOtherOne)`.

**Not available in Laravel Rust:** a `job.dispatched` line, the framework telling packages nothing when a job is dispatched. Log it yourself where it matters: `tracing::info!("job.dispatched: ImportStock");`.

Without the feature, a request and each job are traces of their own. The layer still turns Laravel Rust's queue warnings into `job.released_after_exception: <job>` (WARNING) and adds `job.timed_out: <job>` (ERROR) for a job stopped by its timeout.

From a shell:

```sh
owlogs send --level error Deploy failed
tail -F app.log | owlogs pipe --channel app
```

Optional variables: `OWLOGS_ENABLED`, `OWLOGS_BATCH_SIZE`, `OWLOGS_SPOOL_DIR`.

## What is sent

Rows are posted as gzipped JSON to the URL you configure, with your key in the `X-Api-Key` header. A row holds:

- the message, level, target and timestamp of the event;
- the fields of the event and of its `tracing` spans (HTTP request, job or command data, user id when present);
- the source file, line and module of the call;
- for errors, a stack trace;
- `APP_NAME`, `APP_ENV`, `APP_URL` and the git SHA when set.

Values whose key contains `password`, `secret`, `token`, `key`, `authorization`, `cookie`, `credit_card` or `two_factor` are replaced by `********` in fields and query strings (`Config::redact_keys`). **Messages, errors and stack traces are sent as written.**

When `OWLOGS_SPOOL_DIR` is set, batches that could not be sent are written to that folder and sent again later.

Each batch carries an `X-Owlogs-Batch-Id`; a batch sent again after a timeout, a network error or a 429/5xx keeps its id, so the server stores it once. A batch refused as too large (413) is sent again in halves, and `Retry-After` sets the pause.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Contributing

This repository is a published copy, rewritten at each release: pull requests are not merged here. Please open an issue instead.

## License

MIT
