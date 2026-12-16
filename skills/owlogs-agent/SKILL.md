---
name: owlogs-agent
description: Use when adding, reviewing or debugging logging in a Rust or Laravel Rust application that uses owlogs-client (Owlogs), when adding a job or an event to such an application, or when its logs do not show as one workflow.
---

# Owlogs in a Laravel Rust application

Owlogs groups everything one request, command or scheduled task causes (events, sync and queued jobs, the jobs those dispatch) into one workflow, to debug it from start to end. Keep that workflow whole.

## Setup

- `owlogs-client` with the `laravel` feature, its `OwlogsLayer` in the tracing subscriber, and `OwlogsMiddleware` prepended to the HTTP middleware.
- Without the feature, each request and job is a workflow of its own.

## Two things to add as you write code

1. **Every new job** gets `TraceJob`:

```rust,ignore
#[job]
impl ImportStock {
    fn middleware(&self) -> owlogs_client::laravel::TraceJob {
        owlogs_client::laravel::TraceJob
    }
}
```

With other middleware: `(TraceJob, …)`, `TraceJob` first. Without it the job logs no start or end, and if it dispatches before logging anything, the next job hangs one level too high.

2. **Every new event** that matters to follow gets a listener:

```rust,ignore
events.listen_at_dispatch(owlogs_client::laravel::log_event::<OrderPlaced>);
```

## Writing code

- Log with `tracing` (`tracing::info!(order_id, "order.paid")`).
- A task started with `tokio::spawn` loses the context: use `laravel::task::spawn`.
- Laravel Rust cannot tell packages that a job was dispatched. Where the moment matters, log it: `tracing::info!("job.dispatched: ImportStock");`.
- Do not log what the package already logs: `route.matched`, validation failures, job start, end and retries.
- Log actions and decisions, not reads. Never log passwords, tokens or card data.

## Timing a step

Use `owlogs_client::measure` for how long a step takes, not a log line:

```rust,ignore
let pdf = measure::track("generate_pdf", serde_json::Value::Null, || render(&order));
let stock = measure::track_async("call_api", serde_json::Value::Null, fetch()).await;
measure::checkpoint("cache_hit", serde_json::json!({ "entry": "user:42" }));
```

- Also `start(label, meta)` / `stop(label, meta)`.
- It works only inside a request, command, scheduled task or job span; elsewhere it does nothing, also in a `tokio::spawn` task without that span.
- Requests, commands, tasks and jobs are already measured: add only the steps inside them.
- Keep labels constant (`"call_api"`, the variable part in `meta`), and do not measure in a tight loop: the list is capped.
