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
owlogs-client = { git = "https://github.com/skeylup/owlogs-agent-rust" }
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

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

MIT
