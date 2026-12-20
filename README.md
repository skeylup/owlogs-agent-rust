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
owlogs-client = { git = "https://github.com/skeylup/owlogs-agent-rust", tag = "v0.4.0" }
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

### Measures

Named durations inside a request, a command, a scheduled task or a job, as the PHP agent's `Measure`:

```rust,ignore
use owlogs_client::measure;
use serde_json::{Value, json};

let pdf = measure::track("generate_pdf", Value::Null, || render(&order));
let stock = measure::track_async("call_api", json!({ "api": "stock" }), fetch()).await;

measure::start("import", Value::Null);
// …
measure::stop("import", json!({ "rows": 120 }));

measure::checkpoint("cache_hit", json!({ "entry": "user:42" }));
```

A unit of work is a `tracing` span named `request`, `command`, `scheduled_task` or `job` seen by `OwlogsLayer`. Laravel Rust opens them for you; in another application, open them yourself (`tracing::info_span!("job", job = "ImportStock")`, and `.instrument(span)` for a future).

- **Outside a unit these functions do nothing** (the closures and futures still run). So does a task spawned without its caller's span, and a worker or a server command (`queue:work`, `serve`…).
- Each row carries the measures recorded before it was logged, as `{label, duration_ms, meta}`, while that list is at most 4096 bytes of JSON; past that, only the unit's final row carries it.
- Every unit gets one of its own when it ends: `request`, `command` (`meta.command`), `scheduled_task` (`meta.task`), `job` (`meta.job`).
- A job run inside a request or a command records into it.
- When the outermost unit ends, the last of its rows (its nested jobs' included) still waiting to be sent gets the final list, and the unit's `duration_ms` if it has none: no extra row. If they have all left and you recorded a measure, one `owlogs.measures` row (INFO) carries them.
- A list is kept under 30 000 bytes of JSON (the server empties a longer one): later measures are left out.
- A label is cut at 200 characters, a `meta` over 4096 bytes of JSON is replaced by `{"truncated": true}`, and a unit holds at most 100 `start`s not yet stopped: further ones are ignored.

**Gaps with the PHP agent**

- Nothing else is measured on its own: no database queries, outgoing HTTP calls or other automatic entries.
- No `all()`, `totalMs()` or `clear()`.
- `meta` is passed on every call (`Value::Null` for none), and is redacted like the other fields.
- A unit ends when its span closes. Work spawned with that span (or a span under it) and still running keeps it open and counts in its duration; a span still open when the process exits gives no final list.
- Rows leave when a batch is full or after the flush interval (2 s). For a unit whose rows have all left and with no measure of yours, the final list and `duration_ms` are not sent.
- The final list is not added to a row logged with its own `span_id` or `trace_id` field. Of the jobs nested in a unit, only the rows of the latest 1000 can get it.
- Without the `laravel` feature, the rows of a job run inside a request keep their own `trace_id`: the final list goes to a row of the request, or to an `owlogs.measures` row.

### Laravel Rust

With the `laravel` feature, `owlogs_client::laravel::OwlogsMiddleware` logs what the layer cannot see:

```toml
owlogs-client = { git = "https://github.com/skeylup/owlogs-agent-rust", tag = "v0.4.0", features = ["laravel"] }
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

**Not available in Laravel Rust:** a `job.dispatched` line, the framework telling packages nothing when a job is dispatched. Log it yourself where it matters: `tracing::info!("job.dispatched: ImportStock");`. Nor a `job.failed` line, nor `http.error` and `http.connection_failed` lines: the client does not listen to the framework's HTTP client.

**Levels:** `job.exception` is a WARNING, an ERROR on the `sync` connection. The attempt does not tell how many tries are left and the worker decides after the middleware, so the line cannot know whether the job will be retried; a job that fails for good is already reported as an ERROR by the framework itself, which is the line to alert on.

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
- the measures of the unit of work, and its duration on its last row;
- for errors, a stack trace;
- `APP_NAME`, `APP_ENV`, `APP_URL` and the git SHA when set.

Before a row is queued, the values of sensitive keys are replaced by `********` in fields and query strings. The list is shared by every Owlogs agent (`owlogs_protocol::redaction`): secrets (password, token, key, signature, session id, DSN…), payment data (card, cvc/cvv, expiry, last4, IBAN, BIC, account numbers, Stripe and Cashier fields), one-time codes and 2FA (otp, totp, mfa, pin, recovery codes) and identity numbers (ssn, nir, passport, tax id). Keys are compared segment by segment, case and separators aside (`cardNumber` = `card_number`; `pin` never matches `shipping`). Card numbers, IBANs and JWTs are also hidden inside any other text value.

- `Config::redact_keys` / `OWLOGS_REDACT_KEYS` (comma separated): your own patterns, added to the list;
- `Config::redact_builtin = false` / `OWLOGS_REDACT_BUILTIN=false`: only your patterns;
- `Config::redact_values = false` / `OWLOGS_REDACT_VALUES=false`: no card, IBAN or JWT detection in values.

**Messages, errors and stack traces are sent as written.**

### Rules of your workspace

The Privacy page of your workspace can drop, mask, hash or partly keep a field (a key of the context, a query parameter, the IP, the user ID, the user agent). The client fetches the rules that do not need a secret (everything but `hash`) from `…/api/owlogs/rules` with your API key, once at the start and every 10 minutes, and applies them to each batch just before it is sent: what a rule hides never leaves your server. The server applies the same rules again to what it receives, so a row sent before the rules arrived, or by an older client, is cleaned too.

- Fetching happens in the background: logging and `flush` never wait for it. If the server does not answer (or answers something else), the last good rules stay in force.
- The first batches, those replayed from the spool and those queued before the first answer leave as they were logged: the server applies the rules to them. The spool (`OWLOGS_SPOOL_DIR`) keeps rows as logged, before the rules.
- A rule that partly keeps a value after a `hash` rule on the same field stays on the server (it hashes the whole value first).
- `OWLOGS_RULES=false` turns the fetch off; `OWLOGS_RULES_URL` sets another address (by default the ingest URL with `/ingest` replaced by `/rules`).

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
