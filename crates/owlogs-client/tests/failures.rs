//! What the reporter does when the server, the network or the disk fail, and
//! with settings at their limits.

use std::sync::atomic::Ordering;
use std::time::Duration;

use owlogs_client::spool::{MAX_SPOOL_BYTES, Spool};
use owlogs_client::{Client, Config, Reporter, SendError};
use owlogs_protocol::LogRecord;

mod common;

use common::{FakeOwlogs, Reply};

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
        ..Config::default()
    }
}

fn counts(reporter: &Reporter) -> (u64, u64) {
    let stats = reporter.stats();
    (
        stats.sent.load(Ordering::Relaxed),
        stats.dropped.load(Ordering::Relaxed),
    )
}

/// An address nothing listens on.
fn dead_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("owlogs-failures-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const BUSY: Reply = (
    503,
    "retry-after: 1\r\n",
    r#"{"error":"service_unavailable","message":"busy"}"#,
);

async fn started(replies: Vec<Reply>, config: Config) -> (FakeOwlogs, Reporter) {
    let (fake, url) = FakeOwlogs::start(replies).await;
    (fake, Reporter::start(Client::new(&url, "key"), config))
}

#[tokio::test]
async fn an_exhausted_quota_drops_the_batch_and_holds_the_next_ones() {
    let (fake, reporter) = started(
        vec![(429, "", r#"{"error":"quota_exhausted","message":"over"}"#)],
        config(1),
    )
    .await;

    reporter.report(row("over quota"));
    reporter.report(row("held"));
    assert_eq!(reporter.flush(Duration::from_millis(500)).await, Some(1));
    assert_eq!(counts(&reporter), (0, 1));
    assert!(fake.rows().is_empty());
}

#[tokio::test]
async fn a_single_row_too_large_is_dropped_not_split_for_ever() {
    let (fake, reporter) = started(
        vec![(413, "", r#"{"error":"payload_too_large","message":"big"}"#)],
        config(10),
    )
    .await;

    reporter.report(row("huge"));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    assert_eq!(counts(&reporter), (0, 1));

    reporter.report(row("next"));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    assert_eq!(fake.rows()[0]["message"], "next");
}

#[tokio::test]
async fn an_invalid_key_and_a_redirect_drop_the_batch() {
    let (fake, reporter) = started(
        vec![
            (401, "", r#"{"error":"invalid_api_key","message":"no"}"#),
            // Followed, the redirect would carry the key elsewhere.
            (307, "location: http://127.0.0.1:1/elsewhere\r\n", ""),
        ],
        config(1),
    )
    .await;

    for message in ["bad key", "redirected", "stored"] {
        reporter.report(row(message));
    }
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    assert_eq!(counts(&reporter), (1, 2));
    assert_eq!(fake.rows()[0]["message"], "stored");
}

#[tokio::test]
async fn rows_the_server_rejects_are_counted_as_dropped() {
    let (_fake, reporter) = started(
        vec![(
            202,
            "",
            r#"{"accepted":1,"buffered":0,"rejected":[{"index":1,"field":"message","reason":"required"}]}"#,
        )],
        config(10),
    )
    .await;

    reporter.report(row("ok"));
    reporter.report(row(""));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    assert_eq!(counts(&reporter), (1, 1));
}

#[tokio::test]
async fn an_unreadable_accepted_body_is_not_an_error() {
    let (_fake, url) = FakeOwlogs::start(vec![(200, "", "<html>")]).await;
    let accepted = Client::new(&url, "key").send(vec![row("a")]).await.unwrap();
    assert_eq!(accepted.accepted, 0);
}

#[tokio::test]
async fn a_refusal_without_a_json_body_keeps_its_status() {
    let (_fake, url) = FakeOwlogs::start(vec![(502, "", "<html>Bad gateway</html>")]).await;
    match Client::new(&url, "key").send(vec![row("a")]).await {
        Err(SendError::Refused { status, error, .. }) => {
            assert_eq!((status, error.as_str()), (502, ""));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_unusable_url_or_key_is_a_network_error() {
    for client in [
        Client::with_endpoint("not a url", "key"),
        Client::new(&dead_url(), "a key\nwith a newline"),
    ] {
        assert!(matches!(
            client.send(vec![row("a")]).await,
            Err(SendError::Network(_))
        ));
    }
}

#[tokio::test]
async fn a_partial_batch_leaves_after_the_flush_interval() {
    let (fake, reporter) = started(vec![], config(100)).await;

    reporter.report(row("alone"));
    for _ in 0..100 {
        if !fake.rows().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fake.rows().len(), 1);
}

#[tokio::test]
async fn the_oldest_rows_go_when_the_buffer_is_full() {
    let (fake, reporter) = started(
        vec![BUSY],
        Config {
            max_buffer: 3,
            ..config(1)
        },
    )
    .await;

    reporter.report(row("0"));
    assert_eq!(reporter.flush(Duration::from_millis(200)).await, Some(1));
    for message in ["1", "2", "3"] {
        reporter.report(row(message));
    }
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    let sent: Vec<_> = fake.rows().iter().map(|r| r["message"].clone()).collect();
    assert_eq!(sent, ["1", "2", "3"]);
    assert_eq!(counts(&reporter), (3, 1));
}

/// The worker cannot run between two `report` calls of a current-thread runtime.
#[tokio::test]
async fn a_full_queue_drops_and_counts_without_blocking() {
    let (_fake, reporter) = started(
        vec![],
        Config {
            max_buffer: 2,
            ..config(10)
        },
    )
    .await;

    for message in ["a", "b", "c", "d"] {
        reporter.report(row(message));
    }
    assert_eq!(counts(&reporter).1, 2);
}

#[test]
fn reporting_after_the_runtime_is_gone_is_counted_not_fatal() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let reporter =
        first.block_on(async { Reporter::start(Client::new(&dead_url(), "key"), config(1)) });
    drop(first);

    reporter.report(row("sync"));
    runtime().block_on(async {
        reporter.report_async(row("async")).await;
        assert_eq!(reporter.flush(Duration::from_secs(1)).await, None);
    });
    assert_eq!(counts(&reporter), (0, 2));
}

#[tokio::test]
async fn a_batch_the_network_keeps_refusing_is_dropped_without_a_spool() {
    let reporter = Reporter::start(
        Client::new(&dead_url(), "key"),
        Config {
            max_attempts: 2,
            ..config(10)
        },
    );

    reporter.report(row("nowhere"));
    // One backoff of 2 s, then the second and last attempt.
    assert_eq!(reporter.flush(Duration::from_secs(10)).await, Some(0));
    assert_eq!(counts(&reporter), (0, 1));
}

#[tokio::test]
async fn an_unusable_spool_drops_the_batch() {
    // The spool's folder is a plain file: nothing can be written in it.
    let blocked = temp_dir("blocked");
    std::fs::write(&blocked, "").unwrap();

    // The spool itself is a folder: it can be neither read nor written.
    let folder = temp_dir("folder");
    std::fs::create_dir_all(Spool::new(&folder).path()).unwrap();

    for dir in [&blocked, &folder] {
        let reporter = Reporter::start(
            Client::new(&dead_url(), "key"),
            Config {
                max_attempts: 1,
                spool_dir: Some(dir.clone()),
                ..config(1)
            },
        );

        reporter.report(row("nowhere to go"));
        assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
        assert_eq!(counts(&reporter), (0, 1), "{}", dir.display());
    }

    std::fs::remove_dir_all(folder).ok();
    std::fs::remove_file(blocked).ok();
}

#[tokio::test]
async fn a_full_spool_drops_the_batch() {
    let dir = temp_dir("full");
    let reporter = Reporter::start(
        Client::new(&dead_url(), "key"),
        Config {
            max_attempts: 1,
            spool_dir: Some(dir.clone()),
            ..config(1)
        },
    );
    // Lets the worker replay the still empty spool, then fills it.
    tokio::task::yield_now().await;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::File::create(Spool::new(&dir).path())
        .unwrap()
        .set_len(MAX_SPOOL_BYTES)
        .unwrap();

    reporter.report(row("one too many"));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    assert_eq!(counts(&reporter), (0, 1));
    assert_eq!(
        std::fs::metadata(Spool::new(&dir).path()).unwrap().len(),
        MAX_SPOOL_BYTES
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn a_flush_without_a_time_limit_does_not_panic() {
    let (fake, reporter) = started(vec![], config(10)).await;

    reporter.report(row("a"));
    assert_eq!(reporter.flush(Duration::MAX).await, Some(0));
    assert_eq!(fake.rows().len(), 1);
}

#[tokio::test]
async fn an_extreme_flush_interval_still_delivers() {
    for flush_interval in [Duration::ZERO, Duration::MAX] {
        let (fake, reporter) = started(
            vec![],
            Config {
                flush_interval,
                ..config(10)
            },
        )
        .await;
        // A late tick is where an unbounded period overflows.
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(30));

        reporter.report(row("a"));
        assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
        assert_eq!(fake.rows().len(), 1, "{flush_interval:?}");
    }
}

#[tokio::test]
async fn extreme_buffer_sizes_are_brought_back_into_range() {
    for max_buffer in [0, usize::MAX] {
        let (fake, reporter) = started(
            vec![],
            Config {
                max_buffer,
                ..config(10)
            },
        )
        .await;

        reporter.report(row("a"));
        assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
        assert_eq!(fake.rows().len(), 1, "{max_buffer}");
        assert_eq!(counts(&reporter), (1, 0), "{max_buffer}");
    }
}

#[tokio::test]
async fn an_absurd_retry_after_date_does_not_kill_the_worker() {
    let (fake, reporter) = started(
        vec![(
            503,
            "retry-after: Mon, 1 Jan 9223372036854775807 00:00:00 GMT\r\n",
            r#"{"error":"service_unavailable","message":"busy"}"#,
        )],
        config(10),
    )
    .await;

    reporter.report(row("held"));
    assert_eq!(reporter.flush(Duration::from_millis(300)).await, Some(1));
    assert!(fake.rows().is_empty());
}
