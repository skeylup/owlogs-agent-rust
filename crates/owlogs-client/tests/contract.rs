//! The batch this client really sends, checked against the shared contract in
//! `crates/owlogs-protocol/contract` (see `agents/TESTING.md`).
//!
//! `OWLOGS_CONTRACT_WRITE=1 cargo test -p owlogs-client --test contract` rewrites
//! `generated/rust-client.json`; otherwise the shape of the batch must match it.

use std::collections::BTreeMap;
use std::time::Duration;

use owlogs_client::layer::OwlogsLayer;
use owlogs_client::{Client, Config, Defaults, Reporter};
use owlogs_protocol::{LogRecord, limits};
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt;

mod common;

use common::FakeOwlogs;

const GENERATED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../owlogs-protocol/contract/generated/rust-client.json"
);
const FIXED_TIME: &str = "2026-12-13 10:00:00.000";

/// Key to JSON type for each row: what must not drift without the contract noticing.
fn shapes(rows: &[Value]) -> Vec<BTreeMap<String, &'static str>> {
    rows.iter()
        .map(|row| {
            row.as_object()
                .expect("a row is an object")
                .iter()
                .map(|(key, value)| {
                    let kind = match value {
                        Value::Null => "null",
                        Value::Bool(_) => "bool",
                        Value::Number(_) => "number",
                        Value::String(_) => "string",
                        Value::Array(_) => "array",
                        Value::Object(_) => "object",
                    };
                    (key.clone(), kind)
                })
                .collect()
        })
        .collect()
}

async fn shipped_rows() -> Vec<Value> {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let config = Config {
        batch_size: 50,
        flush_interval: Duration::from_millis(50),
        defaults: Defaults {
            app_name: Some("shop".to_owned()),
            app_env: Some("production".to_owned()),
            ..Defaults::default()
        },
        ..Config::default()
    };
    let reporter = Reporter::start(Client::new(&url, "key"), config);
    let subscriber = tracing_subscriber::registry()
        .with(OwlogsLayer::new(reporter.clone()).capture_backtraces(false));

    tracing::subscriber::with_default(subscriber, || {
        let request =
            tracing::info_span!("request", id = "req-1", method = "GET", path = "/reports/7");
        let _entered = request.enter();
        tracing::info!(order = 42, "Looking up the report");
        tracing::warn!("Café résumé 日本語");
        tracing::error!(
            target: "laravel::errors",
            r#type = "core::io::error::Error",
            location = "src/http/handlers/reports.rs:42:31",
            "No such file or directory"
        );
    });
    reporter
        .report_async(LogRecord {
            message: "Oversized caller".to_owned(),
            level: 300,
            level_name: "WARNING".to_owned(),
            logged_at: owlogs_client::time::now_utc(),
            caller_file: Some(format!("/{}.rs", "a".repeat(700))),
            caller_method: Some("m".repeat(400)),
            ..LogRecord::default()
        })
        .await;
    reporter.flush(Duration::from_secs(5)).await;

    let mut rows = fake.rows();
    for row in &mut rows {
        row["logged_at"] = json!(FIXED_TIME);
    }
    rows
}

#[tokio::test]
async fn the_batch_the_client_sends_has_the_shape_recorded_in_the_contract() {
    let rows = shipped_rows().await;
    assert!(rows.len() >= 4, "{} rows shipped", rows.len());

    if std::env::var("OWLOGS_CONTRACT_WRITE").as_deref() == Ok("1") {
        let body = serde_json::to_string_pretty(&json!({ "logs": rows })).unwrap();
        std::fs::write(GENERATED, body + "\n").unwrap();
    }

    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(GENERATED).unwrap()).unwrap();
    let recorded = recorded["logs"].as_array().expect("logs").clone();
    assert_eq!(shapes(&rows), shapes(&recorded));
}

#[tokio::test]
async fn the_client_shortens_oversized_columns_before_sending() {
    let rows = shipped_rows().await;
    let oversized = rows
        .iter()
        .find(|row| row["message"] == "Oversized caller")
        .expect("the oversized row");

    assert_eq!(
        oversized["caller_file"].as_str().map(str::len),
        Some(limits::CALLER_FILE)
    );
    assert_eq!(
        oversized["caller_method"].as_str().map(str::len),
        Some(limits::CALLER_METHOD)
    );
}
