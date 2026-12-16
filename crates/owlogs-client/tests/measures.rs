//! `measure`: what each row carries, and what the end of a unit of work adds.

use std::time::Duration;

use owlogs_client::layer::OwlogsLayer;
use owlogs_client::{Client, Config, Reporter, measure};
use serde_json::{Value, json};
use tracing::Instrument;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::layer::SubscriberExt;

mod common;

use common::FakeOwlogs;

struct App {
    fake: FakeOwlogs,
    reporter: Reporter,
    _subscriber: DefaultGuard,
}

impl App {
    /// With `batch_size` 1 every row leaves at once; with a larger one the
    /// rows stay in the buffer until the flush.
    async fn start(batch_size: usize) -> Self {
        let (fake, url) = FakeOwlogs::start(vec![]).await;
        let config = Config {
            batch_size,
            flush_interval: Duration::from_secs(3600),
            ..Config::default()
        };
        let reporter = Reporter::start(Client::new(&url, "key"), config);
        // The interval's first tick is immediate: let it pass.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let subscriber = tracing_subscriber::registry().with(OwlogsLayer::new(reporter.clone()));
        Self {
            fake,
            reporter,
            _subscriber: tracing::subscriber::set_default(subscriber),
        }
    }

    async fn rows(&self) -> Vec<Value> {
        assert_eq!(self.reporter.flush(Duration::from_secs(5)).await, Some(0));
        self.fake.rows()
    }
}

fn labels(row: &Value) -> Vec<&str> {
    row["measures"]
        .as_array()
        .map(|measures| {
            measures
                .iter()
                .filter_map(|measure| measure["label"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_measure_after_the_last_line_of_a_request_reaches_the_server() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "r-1", method = "GET", path = "orders").in_scope(|| {
        measure::checkpoint("early", json!({ "key": "hidden", "hit": true }));
        tracing::info!("first");
        tracing::info!("last");
        let total = measure::track("late", Value::Null, || {
            std::thread::sleep(Duration::from_millis(5));
            42
        });
        assert_eq!(total, 42);
    });
    let rows = app.rows().await;

    assert_eq!(rows.len(), 2, "{rows:?}");
    // A snapshot at log time.
    assert_eq!(labels(&rows[0]), ["early"]);
    assert!(rows[0].get("duration_ms").is_none());
    assert_eq!(rows[0]["measures"][0]["duration_ms"], json!(0.0));
    assert_eq!(
        rows[0]["measures"][0]["meta"],
        json!({ "key": "********", "hit": true })
    );
    // The final list on the last row.
    assert_eq!(rows[1]["message"], "last");
    assert_eq!(labels(&rows[1]), ["early", "late", "request"]);
    let late = rows[1]["measures"][1]["duration_ms"].as_f64().unwrap();
    assert!(late >= 5.0, "{late}");
    assert_eq!((late * 100.0).round() / 100.0, late);
    assert_eq!(rows[1]["measures"][1]["meta"], json!({}));
    assert!(rows[1]["duration_ms"].as_i64().unwrap() >= 5);
}

#[tokio::test]
async fn a_job_has_its_own_measure_and_spans_of_an_async_unit_are_followed() {
    let app = App::start(100).await;

    async {
        tracing::info!("working");
        measure::start("by_hand", json!({ "a": 1 }));
        tokio::task::yield_now().await;
        let stopped = measure::stop("by_hand", json!({ "b": 2 }));
        assert!(stopped.is_some());
        assert_eq!(measure::stop("by_hand", Value::Null), None);
        let value = measure::track_async("awaited", Value::Null, async {
            tokio::task::yield_now().await;
            7
        })
        .await;
        assert_eq!(value, 7);
    }
    .instrument(tracing::info_span!("job", id = "j-1", job = "SendMail"))
    .await;
    let rows = app.rows().await;

    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(labels(&rows[0]), ["by_hand", "awaited", "job"]);
    assert_eq!(rows[0]["measures"][0]["meta"], json!({ "a": 1, "b": 2 }));
    assert_eq!(rows[0]["measures"][2]["meta"], json!({ "job": "SendMail" }));
    assert!(rows[0].get("duration_ms").is_some());
}

#[tokio::test]
async fn a_sync_job_records_into_the_request_that_runs_it() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "r-1").in_scope(|| {
        tracing::info!("before");
        tracing::info_span!("job", job = "Inline").in_scope(|| {
            measure::checkpoint("inside_job", Value::Null);
            tracing::info!("in the job");
        });
        measure::checkpoint("after_job", Value::Null);
        tracing::info!("after");
    });
    let rows = app.rows().await;

    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(labels(&rows[1]), ["inside_job"]);
    // The job's end amends nothing: it is not the outermost unit.
    assert!(rows[1].get("duration_ms").is_none());
    assert_eq!(
        labels(&rows[2]),
        ["inside_job", "job", "after_job", "request"]
    );
}

#[tokio::test]
async fn commands_and_scheduled_tasks_are_units() {
    let app = App::start(100).await;

    tracing::info_span!("command", command = "migrate").in_scope(|| {
        tracing::info!("migrating");
        measure::checkpoint("done", Value::Null);
    });
    tracing::info_span!("scheduled_task", task = "prune").in_scope(|| {
        tracing::info!("pruning");
    });
    let rows = app.rows().await;

    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(labels(&rows[0]), ["done", "command"]);
    assert_eq!(
        rows[0]["measures"][1]["meta"],
        json!({ "command": "migrate" })
    );
    assert_eq!(labels(&rows[1]), ["scheduled_task"]);
    assert_eq!(rows[1]["measures"][0]["meta"], json!({ "task": "prune" }));
    assert_ne!(rows[0]["trace_id"], rows[1]["trace_id"]);
}

#[tokio::test]
async fn once_the_rows_are_gone_only_user_measures_give_a_row() {
    let app = App::start(1).await;

    tracing::info_span!("request", id = "r-1", method = "GET", path = "a").in_scope(|| {
        tracing::info!("sent at once");
    });
    tracing::info_span!("request", id = "r-2", method = "POST", path = "b").in_scope(|| {
        tracing::info!("sent at once too");
        measure::checkpoint("mine", Value::Null);
    });
    // No line at all.
    tracing::info_span!("command", command = "quiet").in_scope(|| {
        measure::checkpoint("silent_work", Value::Null);
    });
    tracing::info_span!("command", command = "nothing").in_scope(|| {});
    let rows = app.rows().await;
    let messages: Vec<&str> = rows
        .iter()
        .filter_map(|row| row["message"].as_str())
        .collect();

    assert_eq!(
        messages,
        [
            "sent at once",
            "sent at once too",
            "owlogs.measures",
            "owlogs.measures"
        ]
    );
    let alone = &rows[2];
    assert_eq!(alone["level_name"], "INFO");
    assert_eq!(alone["level"], 200);
    assert_eq!(alone["trace_id"], rows[1]["trace_id"]);
    assert_eq!(alone["span_id"], rows[1]["span_id"]);
    assert_eq!(alone["origin"], "http");
    assert_eq!(alone["uri"], "b");
    assert_eq!(labels(alone), ["mine", "request"]);
    assert!(alone.get("duration_ms").is_some());
    assert_eq!(labels(&rows[3]), ["silent_work", "command"]);
    assert_eq!(rows[3]["origin"], "cli");
}

#[tokio::test]
async fn outside_a_unit_nothing_is_recorded() {
    let app = App::start(100).await;

    let work = || {
        measure::start("a", Value::Null);
        assert_eq!(measure::stop("a", Value::Null), None);
        measure::checkpoint("b", Value::Null);
        assert_eq!(measure::track("c", Value::Null, || 1), 1);
        tracing::info!("plain");
    };
    work();
    tracing::info_span!("custom").in_scope(work);
    // A worker is not a unit of work.
    tracing::info_span!("command", command = "queue:work").in_scope(work);
    let rows = app.rows().await;

    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.get("measures").is_none()));
}

#[tokio::test]
async fn the_list_stays_within_the_size_the_server_accepts() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "r-1").in_scope(|| {
        for _ in 0..1000 {
            measure::checkpoint("step", json!({ "note": "x".repeat(100) }));
        }
        tracing::info!("done");
    });
    let rows = app.rows().await;

    let size = serde_json::to_vec(&rows[0]["measures"]).unwrap().len();
    assert!((25_000..=32_768).contains(&size), "{size}");
    assert_eq!(labels(&rows[0]).last(), Some(&"request"));
}

/// With the `laravel` feature a request and the jobs it dispatches share a
/// trace; two units with the same id do without it.
#[tokio::test]
async fn a_unit_never_completes_the_row_of_another_unit_of_its_trace() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "t-1").in_scope(|| {
        tracing::info!("theirs");
    });
    tracing::info_span!("job", id = "t-1", job = "Quiet").in_scope(|| {
        measure::checkpoint("mine", Value::Null);
    });
    let rows = app.rows().await;

    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["trace_id"], rows[1]["trace_id"]);
    assert_eq!(labels(&rows[0]), ["request"]);
    assert_eq!(rows[1]["message"], "owlogs.measures");
    assert_eq!(labels(&rows[1]), ["mine", "job"]);
}

#[tokio::test]
async fn units_running_together_complete_their_own_last_row() {
    let app = App::start(100).await;

    let first = tracing::info_span!("request", id = "t-1");
    let second = tracing::info_span!("job", id = "t-1", job = "Other");
    first.in_scope(|| {
        measure::checkpoint("of_first", Value::Null);
        tracing::info!("first");
    });
    second.in_scope(|| {
        measure::checkpoint("of_second", Value::Null);
        tracing::info!("second");
    });
    drop(first);
    drop(second);
    let rows = app.rows().await;

    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(labels(&rows[0]), ["of_first", "request"]);
    assert_eq!(labels(&rows[1]), ["of_second", "job"]);
}

#[tokio::test]
async fn the_row_of_a_nested_unit_belongs_to_the_outer_one() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "r-1").in_scope(|| {
        tracing::info!("before");
        tracing::info_span!("job", job = "Inline").in_scope(|| {
            tracing::info!("in the job");
        });
    });
    let rows = app.rows().await;

    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_ne!(rows[0]["span_id"], rows[1]["span_id"]);
    assert_eq!(labels(&rows[1]), ["job", "request"]);
}

#[tokio::test]
async fn pending_starts_are_limited() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "r-1").in_scope(|| {
        for index in 0..=100 {
            measure::start(&format!("s{index}"), Value::Null);
        }
        assert_eq!(measure::stop("s100", Value::Null), None);
        // Restarting a pending label needs no room.
        measure::start("s0", json!({ "again": true }));
        assert!(measure::stop("s0", Value::Null).is_some());
        // A stop makes room.
        measure::start("s100", Value::Null);
        assert!(measure::stop("s100", Value::Null).is_some());
        tracing::info!("done");
    });
    let rows = app.rows().await;

    assert_eq!(labels(&rows[0]), ["s0", "s100", "request"]);
    assert_eq!(rows[0]["measures"][0]["meta"], json!({ "again": true }));
}

#[tokio::test]
async fn labels_and_meta_are_limited() {
    let app = App::start(100).await;
    let long = "é".repeat(1_000);
    let note = || json!({ "note": "x".repeat(2_000) });

    tracing::info_span!("request", id = "r-1").in_scope(|| {
        measure::start(&long, Value::Null);
        assert!(measure::stop(&long, Value::Null).is_some());
        measure::checkpoint("big", json!({ "note": "x".repeat(5_000) }));
        // Each half fits, not the two together.
        measure::start("merged", note());
        let more = json!({ "other": "x".repeat(2_500) });
        assert!(measure::stop("merged", more).is_some());
        measure::track("fits", note(), || ());
        tracing::info!("done");
    });
    let rows = app.rows().await;
    let measures = &rows[0]["measures"];

    assert_eq!(measures[0]["label"], "é".repeat(200));
    assert_eq!(measures[1]["meta"], json!({ "truncated": true }));
    assert_eq!(measures[2]["meta"], json!({ "truncated": true }));
    assert_eq!(measures[3]["meta"], note());
}

#[tokio::test]
async fn a_row_carries_a_long_list_only_when_it_is_the_final_one() {
    let app = App::start(100).await;

    tracing::info_span!("request", id = "r-1").in_scope(|| {
        for _ in 0..60 {
            measure::checkpoint("step", json!({ "note": "x".repeat(100) }));
            tracing::info!("step done");
        }
    });
    let rows = app.rows().await;
    let size = |row: &Value| serde_json::to_vec(&row["measures"]).unwrap().len();
    let (last, earlier) = rows.split_last().unwrap();

    let carried: Vec<usize> = earlier
        .iter()
        .take_while(|row| row.get("measures").is_some())
        .map(size)
        .collect();
    let largest = *carried.last().unwrap();
    // Up to the limit, and nothing once past it.
    assert!((3_900..=4_096).contains(&largest), "{largest}");
    assert!(
        earlier[carried.len()..]
            .iter()
            .all(|row| row.get("measures").is_none())
    );
    assert_eq!(labels(last).len(), 61);
    assert!(size(last) > 4_096);
}
