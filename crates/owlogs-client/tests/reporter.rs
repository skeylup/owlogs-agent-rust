//! The background reporter and the tracing layer against a tiny local
//! HTTP server that plays the Owlogs ingest API.

use std::time::Duration;

use owlogs_client::layer::OwlogsLayer;
use owlogs_client::{Client, Config, Defaults, Reporter};
use owlogs_protocol::LogRecord;
use tracing_subscriber::layer::SubscriberExt;

mod common;

use common::FakeOwlogs;

fn row(message: &str) -> LogRecord {
    LogRecord {
        message: message.to_owned(),
        level: 200,
        level_name: "INFO".to_owned(),
        logged_at: owlogs_client::time::now_utc(),
        ..LogRecord::default()
    }
}

fn config(batch_size: usize) -> Config {
    Config {
        batch_size,
        flush_interval: Duration::from_millis(50),
        defaults: Defaults {
            app_name: Some("shop".to_owned()),
            app_env: Some("production".to_owned()),
            ..Defaults::default()
        },
        ..Config::default()
    }
}

#[tokio::test]
async fn batches_rows_and_stamps_the_defaults() {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(2));

    for index in 0..5 {
        reporter.report(row(&format!("row {index}")));
    }
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    let rows = fake.rows();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["message"], "row 0");
    assert_eq!(rows[4]["message"], "row 4");
    assert_eq!(rows[0]["app_name"], "shop");
    assert_eq!(rows[0]["app_env"], "production");
    assert_eq!(rows[0]["runtime"], "rust");
    assert!(
        fake.batches
            .lock()
            .unwrap()
            .iter()
            .all(|batch| batch.len() <= 2)
    );
    assert_eq!(
        reporter
            .stats()
            .sent
            .load(std::sync::atomic::Ordering::Relaxed),
        5
    );
}

#[tokio::test]
async fn keeps_the_batch_when_the_server_asks_to_retry_later() {
    let (fake, url) = FakeOwlogs::start(vec![(
        503,
        "retry-after: 1\r\n",
        r#"{"error":"service_unavailable","message":"busy"}"#,
    )])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(10));

    reporter.report(row("kept"));
    // The pause (1 s) ends after this deadline: the row is still pending.
    assert_eq!(reporter.flush(Duration::from_millis(300)).await, Some(1));
    assert!(fake.rows().is_empty(), "paused after the 503");

    // A longer flush waits the pause out and delivers it.
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    let rows = fake.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["message"], "kept");
}

#[tokio::test]
async fn drops_an_invalid_batch_and_carries_on() {
    let (fake, url) = FakeOwlogs::start(vec![(
        422,
        "",
        r#"{"error":"invalid_batch","message":"bad"}"#,
    )])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(1));

    reporter.report(row("refused"));
    reporter.report(row("accepted"));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    let rows = fake.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["message"], "accepted");
    assert_eq!(
        reporter
            .stats()
            .dropped
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[tokio::test]
async fn the_layer_ships_laravel_spans_and_errors() {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(50));
    let subscriber = tracing_subscriber::registry()
        .with(OwlogsLayer::new(reporter.clone()).capture_backtraces(false));

    tracing::subscriber::with_default(subscriber, || {
        let request = tracing::info_span!(
            "request",
            id = "req-1",
            method = "GET",
            path = "/reports/7",
            route = "/reports/{report}"
        );
        let _entered = request.enter();
        tracing::info!(order = 42, "Looking up the report");
        tracing::error!(
            target: "laravel::errors",
            r#type = "core::io::error::Error",
            location = "src/http/handlers/reports.rs:42:31",
            "No such file or directory"
        );
        tracing::info!(target: "owlogs_client", "never shipped");
    });
    reporter.flush(Duration::from_secs(5)).await;

    let rows = fake.rows();
    assert_eq!(rows.len(), 2);
    let info = &rows[0];
    assert_eq!(info["message"], "Looking up the report");
    assert_eq!(info["level"], 200);
    assert_eq!(info["trace_id"], "req1");
    assert_eq!(info["origin"], "http");
    assert_eq!(info["http_method"], "GET");
    assert_eq!(info["uri"], "/reports/7");
    assert_eq!(info["route_name"], "/reports/{report}");
    assert_eq!(info["context"]["order"], 42);

    let error = &rows[1];
    assert_eq!(error["level"], 400);
    assert_eq!(error["level_name"], "ERROR");
    assert_eq!(error["channel"], "laravel::errors");
    assert_eq!(
        error["stacktrace"],
        "core\\io\\error\\Error: No such file or directory\nin src/http/handlers/reports.rs:42"
    );
}

#[tokio::test]
async fn a_server_that_is_down_leaves_rows_pending() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let reporter = Reporter::start(Client::new(&url, "key"), config(10));

    reporter.report(row("lost?"));
    assert_eq!(reporter.flush(Duration::from_millis(500)).await, Some(1));
}

#[tokio::test]
async fn a_huge_retry_after_does_not_kill_the_worker() {
    let (fake, url) = FakeOwlogs::start(vec![(
        429,
        "retry-after: 99999999999\r\n",
        r#"{"error":"volume_rate_limit","message":"slow down"}"#,
    )])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(10));

    reporter.report(row("held"));
    assert_eq!(reporter.flush(Duration::from_millis(300)).await, Some(1));
    // Still alive: it answers and keeps the row.
    assert_eq!(reporter.flush(Duration::from_millis(300)).await, Some(1));
    assert!(fake.rows().is_empty());
}

#[tokio::test]
async fn a_batch_too_large_is_sent_again_in_halves() {
    let (fake, url) = FakeOwlogs::start(vec![(
        413,
        "",
        r#"{"error":"payload_too_large","message":"too big"}"#,
    )])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(10));

    for index in 0..10 {
        reporter.report(row(&format!("row {index}")));
    }
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    let sizes: Vec<usize> = fake.batches.lock().unwrap().iter().map(Vec::len).collect();
    assert_eq!(sizes, [5, 5]);
    assert_eq!(fake.rows().len(), 10);
    assert_eq!(
        reporter
            .stats()
            .dropped
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn long_columns_are_shortened_before_sending() {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(1));

    reporter.report(LogRecord {
        caller_file: Some(format!("/app/{}", "é".repeat(400))),
        caller_method: Some("m".repeat(300)),
        ..row("long")
    });
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    let rows = fake.rows();
    let caller_file = rows[0]["caller_file"].as_str().unwrap();
    assert!(caller_file.len() <= owlogs_protocol::limits::CALLER_FILE);
    assert!(caller_file.len() > 500);
    assert_eq!(
        rows[0]["caller_method"].as_str().unwrap().len(),
        owlogs_protocol::limits::CALLER_METHOD
    );
}

#[tokio::test]
async fn rows_the_network_refused_are_spooled_then_sent_once_it_is_back() {
    let spool_dir =
        std::env::temp_dir().join(format!("owlogs-client-spool-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&spool_dir);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let spooling = Config {
        max_attempts: 1,
        spool_dir: Some(spool_dir.clone()),
        ..config(10)
    };

    let offline = Reporter::start(Client::new(&dead, "key"), spooling.clone());
    offline.report(row("kept on disk"));
    assert_eq!(offline.flush(Duration::from_millis(500)).await, Some(0));
    assert_eq!(
        offline
            .stats()
            .dropped
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    let spool = owlogs_client::spool::Spool::new(&spool_dir);
    assert!(spool.path().exists());

    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let online = Reporter::start(Client::new(&url, "key"), spooling);
    assert_eq!(online.flush(Duration::from_secs(5)).await, Some(0));

    let rows = fake.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["message"], "kept on disk");
    assert!(!spool.path().exists());
    std::fs::remove_dir_all(spool_dir).ok();
}

#[tokio::test]
async fn rows_left_at_shutdown_go_to_the_spool() {
    let spool_dir =
        std::env::temp_dir().join(format!("owlogs-client-spool-down-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&spool_dir);
    let (_fake, url) = FakeOwlogs::start(vec![(
        503,
        "retry-after: 60\r\n",
        r#"{"error":"service_unavailable","message":"busy"}"#,
    )])
    .await;
    let reporter = Reporter::start(
        Client::new(&url, "key"),
        Config {
            spool_dir: Some(spool_dir.clone()),
            ..config(10)
        },
    );

    reporter.report(row("pending at exit"));
    assert_eq!(reporter.flush(Duration::from_millis(300)).await, Some(1));
    drop(reporter);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let rows = owlogs_client::spool::Spool::new(&spool_dir)
        .take(10)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].message, "pending at exit");
    std::fs::remove_dir_all(spool_dir).ok();
}

#[tokio::test]
async fn a_batch_sent_again_keeps_its_id_and_rows_logged_meanwhile_go_apart() {
    let (fake, url) = FakeOwlogs::start(vec![(
        503,
        "retry-after: 1\r\n",
        r#"{"error":"service_unavailable","message":"busy"}"#,
    )])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(10));

    reporter.report(row("first"));
    assert_eq!(reporter.flush(Duration::from_millis(300)).await, Some(1));
    reporter.report(row("logged meanwhile"));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    let ids = fake.batch_ids.lock().unwrap().clone();
    let batches = fake.batches.lock().unwrap().clone();
    assert_eq!(
        ids.len(),
        3,
        "the refused batch, its copy, then the new row"
    );
    assert_eq!(ids[1], ids[0], "the copy keeps the id of the refused batch");
    assert_ne!(ids[2], ids[0]);
    assert!(ids.iter().all(|id| id.len() == 32));
    assert_eq!(batches[0].len(), 1);
    assert_eq!(batches[0][0]["message"], "first");
    assert_eq!(batches[1][0]["message"], "logged meanwhile");
}
