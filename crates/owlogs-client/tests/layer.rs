//! The tracing layer: field types, Laravel Rust's spans, ignored targets and
//! values that fail to format.

use std::fmt;
use std::process::Command;
use std::time::Duration;

use owlogs_client::layer::{OwlogsLayer, monolog_level};
use owlogs_client::{Client, Config, Reporter};
use serde_json::{Value, json};
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

mod common;

use common::FakeOwlogs;

/// Rows shipped by the events `emit` logs under the layer.
async fn shipped(backtraces: bool, emit: impl FnOnce()) -> Vec<Value> {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let reporter = Reporter::start(Client::new(&url, "key"), Config::default());
    let subscriber = tracing_subscriber::registry()
        .with(OwlogsLayer::new(reporter.clone()).capture_backtraces(backtraces));

    tracing::subscriber::with_default(subscriber, emit);
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    fake.rows()
}

#[test]
fn levels_follow_monolog() {
    for (level, expected) in [
        (Level::ERROR, (400, "ERROR")),
        (Level::WARN, (300, "WARNING")),
        (Level::INFO, (200, "INFO")),
        (Level::DEBUG, (100, "DEBUG")),
        (Level::TRACE, (100, "DEBUG")),
    ] {
        assert_eq!(monolog_level(&level), expected);
    }
}

#[tokio::test]
async fn every_field_type_reaches_the_context() {
    let rows = shipped(false, || {
        let error = std::io::Error::other("disk gone");
        tracing::debug!(
            text = "a",
            signed = -3_i64,
            unsigned = 7_u64,
            float = 1.5_f64,
            not_a_number = f64::NAN,
            flag = true,
            error = &error as &(dyn std::error::Error + 'static),
            list = ?vec![1, 2],
            "typed"
        );
        tracing::info!(message = 42);
        tracing::warn!(user_id = 7, trace_id = "t-1", span_id = 99, "ids");
        tracing::info!(user.id = "ada", "dotted");
    })
    .await;

    assert_eq!(
        rows[0]["context"],
        json!({
            "text": "a", "signed": -3, "unsigned": 7, "float": 1.5, "not_a_number": null,
            "flag": true, "error": "disk gone", "list": "[1, 2]",
        })
    );
    assert_eq!(rows[0]["level_name"], "DEBUG");
    assert_eq!(rows[1]["message"], "42");
    assert_eq!(rows[2]["user_id"], 7);
    assert_eq!(rows[2]["trace_id"], "t-1");
    assert_eq!(rows[2]["span_id"], "99");
    assert!(rows[2].get("context").is_none());
    assert_eq!(rows[3]["user_id"], "ada");
}

#[tokio::test]
async fn job_command_and_other_spans_fill_their_columns() {
    let rows = shipped(false, || {
        let job = tracing::info_span!(
            "job",
            id = "job-1",
            name = "SendMail",
            queue = "mails",
            connection = "redis",
            attempt = 2,
            late = tracing::field::Empty
        );
        job.record("late", "recorded");
        job.in_scope(|| tracing::info!("in a job"));

        tracing::info_span!("command", name = "migrate")
            .in_scope(|| tracing::info!("in a command"));
        tracing::info_span!("scheduled_task", task = "prune")
            .in_scope(|| tracing::info!("in a task"));

        let custom = tracing::info_span!(
            "custom",
            trace_id = tracing::field::Empty,
            span_id = "s-9",
            other = 1
        );
        custom.record("trace_id", "t-9");
        custom.in_scope(|| tracing::info!("in a custom span"));
    })
    .await;

    let job = &rows[0];
    assert_eq!(job["origin"], "queue");
    // A job alone is its own trace, without its id's dashes.
    assert_eq!(job["trace_id"], "job1");
    assert_eq!(job["span_id"].as_str().map(str::len), Some(16));
    assert!(job.get("parent_span_id").is_none());
    assert_eq!(job["job_class"], "SendMail");
    assert_eq!(job["queue_name"], "mails");
    assert_eq!(job["connection_name"], "redis");
    assert_eq!(job["job_attempt"], 2);

    assert_eq!(rows[1]["origin"], "cli");
    assert_eq!(rows[1]["context"], json!({"command.name": "migrate"}));
    assert_eq!(rows[2]["origin"], "schedule");
    assert_eq!(rows[2]["context"], json!({"scheduled_task.task": "prune"}));

    assert_eq!(rows[3]["trace_id"], "t-9");
    assert_eq!(rows[3]["span_id"], "s-9");
    assert!(rows[3].get("origin").is_none());
}

#[tokio::test]
async fn the_http_stack_is_never_shipped_but_lookalikes_are() {
    let rows = shipped(false, || {
        tracing::info!(target: "hyper", "no");
        tracing::info!(target: "reqwest::connect", "no");
        tracing::info!(target: "h2::codec", "no");
        tracing::info!(target: "hyperion", "yes");
    })
    .await;

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["channel"], "hyperion");
}

#[tokio::test]
async fn an_error_without_type_location_or_backtrace_has_no_stacktrace() {
    let rows = shipped(false, || {
        tracing::error!("plain");
        tracing::error!(r#type = "app::Oops", "typed only");
        tracing::error!(location = "src/a.rs:3:1", "located only");
    })
    .await;

    assert!(rows[0].get("stacktrace").is_none());
    assert_eq!(rows[1]["stacktrace"], "app\\Oops: typed only");
    assert_eq!(rows[2]["stacktrace"], "Error: located only\nin src/a.rs:3");
}

/// `Display` and `Debug` that report an error, as a half-built value may.
struct Unprintable;

impl fmt::Display for Unprintable {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Err(fmt::Error)
    }
}

impl fmt::Debug for Unprintable {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Err(fmt::Error)
    }
}

impl std::error::Error for Unprintable {}

#[tokio::test]
async fn a_value_that_fails_to_format_never_panics_the_application() {
    let rows = shipped(false, || {
        tracing::info!(broken = %Unprintable, "display");
        tracing::info!(broken = ?Unprintable, "debug");
        tracing::info!(
            broken = &Unprintable as &(dyn std::error::Error + 'static),
            "as an error"
        );
        tracing::info_span!("custom", broken = ?Unprintable)
            .in_scope(|| tracing::info!("in a span"));
    })
    .await;

    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["context"]["broken"], "<unprintable>");
    assert_eq!(rows[1]["context"]["broken"], "<unprintable>");
    assert_eq!(rows[2]["context"]["broken"], "<unprintable>");
}

/// `Backtrace` reads its environment once per process, so this test runs itself
/// again with backtraces on.
#[test]
fn an_error_carries_the_application_frames_of_its_backtrace() {
    if std::env::var_os("OWLOGS_TEST_BACKTRACE").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "an_error_carries_the_application_frames_of_its_backtrace",
            ])
            .env("OWLOGS_TEST_BACKTRACE", "1")
            .env("RUST_LIB_BACKTRACE", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let rows = runtime.block_on(shipped(true, || tracing::error!("boom")));

    let stacktrace = rows[0]["stacktrace"].as_str().unwrap();
    assert!(stacktrace.starts_with("Error: boom\nin "), "{stacktrace}");
    assert!(stacktrace.contains("\n#0 "), "{stacktrace}");
    let frames = rows[0]["frames"].as_array().unwrap();
    assert!(
        frames.iter().any(|frame| frame["in_app"] == true
            && frame["file"]
                .as_str()
                .is_some_and(|file| file.ends_with("tests/layer.rs"))),
        "{frames:?}"
    );
}

#[tokio::test]
async fn a_structured_context_is_merged_and_a_broken_one_is_dropped() {
    let rows = shipped(false, || {
        let context = json!({ "fields": ["email"], "errors": { "email": ["Required."] } }).to_string();
        tracing::warn!(target: "owlogs::validation", owlogs_context = %context, "validation.failed: POST /signup");
        tracing::warn!(owlogs_context = "not json", kept = 1, "broken");
    })
    .await;

    assert_eq!(rows[0]["context"]["fields"], json!(["email"]));
    assert_eq!(rows[0]["context"]["errors"]["email"], json!(["Required."]));
    assert_eq!(rows[1]["context"], json!({ "kept": 1 }));
}

fn job_span() -> tracing::Span {
    tracing::info_span!(target: "laravel::queue", "job", id = "j-1", job = "ChargeOrder", connection = "redis", queue = "payments", attempt = 2)
}

#[tokio::test]
async fn a_retried_attempt_is_a_released_job_and_a_timeout_is_said() {
    let rows = shipped(false, || {
        let _job = job_span().entered();
        tracing::warn!(target: "laravel::queue", job = "ChargeOrder", attempt = 2, retry_in_ms = 5000_u64, "The job failed and will be retried: card declined");
        tracing::warn!(target: "laravel::queue", job = "ChargeOrder", attempt = 3, retry_in_ms = 5000_u64, "The job failed and will be retried: the job ran longer than its timeout of 1m");
        tracing::error!("the job ran longer than its timeout of 1m");
        tracing::info!("charging");
    })
    .await;
    let messages: Vec<&str> = rows
        .iter()
        .map(|row| row["message"].as_str().unwrap_or_default())
        .collect();

    assert_eq!(
        messages,
        [
            "job.released_after_exception: ChargeOrder",
            "job.timed_out: ChargeOrder",
            "job.released_after_exception: ChargeOrder",
            "job.timed_out: ChargeOrder",
            "the job ran longer than its timeout of 1m",
            "charging",
        ]
    );
    assert_eq!(rows[0]["level_name"], "WARNING");
    assert_eq!(rows[0]["context"]["error"], "card declined");
    assert_eq!(rows[0]["context"]["retry_in_ms"], 5000);
    assert_eq!(rows[0]["job_class"], "ChargeOrder");
    assert_eq!(rows[0]["queue_name"], "payments");
    assert_eq!(rows[1]["level_name"], "ERROR");
}
