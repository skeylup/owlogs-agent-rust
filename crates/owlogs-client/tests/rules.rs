//! The interception rules: fetched from the server in the background, applied to what is sent,
//! and never in the way of logging.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use owlogs_client::rules::{self, Rules};
use owlogs_client::{Client, Config, Reporter};
use owlogs_protocol::LogRecord;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MASK_NICKNAME: &str = r#"{"rules":[{"target":"context","path":"nickname","action":"mask"}]}"#;
const NO_RULES: &str = r#"{"rules":[]}"#;

/// One scripted answer of the rules route.
#[derive(Clone, Copy)]
struct Answer {
    status: u16,
    etag: Option<&'static str>,
    body: &'static str,
    delay: Duration,
}

const fn answer(status: u16, etag: Option<&'static str>, body: &'static str) -> Answer {
    Answer {
        status,
        etag,
        body,
        delay: Duration::ZERO,
    }
}

/// What a rules request carried.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fetch {
    api_key: String,
    if_none_match: Option<String>,
}

/// A local server with the two routes the client talks to: `POST /ingest` (accepts everything)
/// and `GET /rules` (plays a script, then repeats its last answer).
#[derive(Clone, Default)]
struct Server {
    script: Arc<Mutex<VecDeque<Answer>>>,
    last: Arc<Mutex<Option<Answer>>>,
    fetches: Arc<Mutex<Vec<Fetch>>>,
    rows: Arc<Mutex<Vec<Value>>>,
}

impl Server {
    async fn start(script: Vec<Answer>) -> (Self, String) {
        let server = Self {
            script: Arc::new(Mutex::new(script.into())),
            ..Self::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(shared.clone().serve(stream));
            }
        });

        (server, url)
    }

    fn next_answer(&self) -> Answer {
        let mut last = self.last.lock().unwrap();
        if let Some(next) = self.script.lock().unwrap().pop_front() {
            *last = Some(next);
        }

        last.unwrap_or(answer(500, None, "{}"))
    }

    async fn serve(self, mut stream: TcpStream) {
        let mut pending = Vec::new();
        loop {
            let header_end = loop {
                if let Some(at) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                let mut chunk = [0u8; 8192];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => pending.extend_from_slice(&chunk[..read]),
                }
            };
            let head = String::from_utf8_lossy(&pending[..header_end]).into_owned();
            let lower = head.to_lowercase();
            let header = |name: &str| {
                head.lines()
                    .find(|line| line.to_lowercase().starts_with(&format!("{name}:")))
                    .and_then(|line| line.split_once(':'))
                    .map(|(_, value)| value.trim().to_owned())
            };
            let length: usize = lower
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            while pending.len() < header_end + length {
                let mut chunk = [0u8; 8192];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => pending.extend_from_slice(&chunk[..read]),
                }
            }
            let body: Vec<u8> = pending
                .drain(..header_end + length)
                .skip(header_end)
                .collect();

            let response = if head.starts_with("GET /rules") {
                self.fetches.lock().unwrap().push(Fetch {
                    api_key: header("x-api-key").unwrap_or_default(),
                    if_none_match: header("if-none-match"),
                });
                let reply = self.next_answer();
                tokio::time::sleep(reply.delay).await;
                let etag = reply
                    .etag
                    .map(|etag| format!("etag: {etag}\r\n"))
                    .unwrap_or_default();
                let payload = if reply.status == 304 { "" } else { reply.body };
                format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{etag}\r\n{payload}",
                    reply.status,
                    payload.len()
                )
            } else {
                let mut json = String::new();
                GzDecoder::new(body.as_slice())
                    .read_to_string(&mut json)
                    .unwrap();
                let logs = serde_json::from_str::<Value>(&json).unwrap()["logs"]
                    .as_array()
                    .unwrap()
                    .clone();
                let accepted = format!(
                    r#"{{"accepted":{},"buffered":0,"rejected":[]}}"#,
                    logs.len()
                );
                self.rows.lock().unwrap().extend(logs);
                format!(
                    "HTTP/1.1 202 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{accepted}",
                    accepted.len()
                )
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    fn fetches(&self) -> Vec<Fetch> {
        self.fetches.lock().unwrap().clone()
    }

    fn rows(&self) -> Vec<Value> {
        self.rows.lock().unwrap().clone()
    }
}

fn config(url: &str) -> Config {
    Config {
        batch_size: 10,
        flush_interval: Duration::from_millis(50),
        rules_url: Some(format!("{url}/rules")),
        // The shortest period the client accepts.
        rules_refresh: owlogs_client::rules::MIN_REFRESH,
        ..Config::default()
    }
}

fn row(nickname: &str) -> LogRecord {
    LogRecord {
        message: "signed in".to_owned(),
        level: 200,
        level_name: "INFO".to_owned(),
        logged_at: owlogs_client::time::now_utc(),
        context: Some(json!({ "nickname": nickname, "plan": "pro" })),
        ..LogRecord::default()
    }
}

async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "gave up waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Sends one row and returns the `nickname` the server stored for it.
async fn shipped_nickname(server: &Server, reporter: &Reporter, nickname: &str) -> String {
    let before = server.rows().len();
    reporter.report(row(nickname));
    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));

    server.rows()[before]["context"]["nickname"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Rows are sent as fast as they are reported, so the first ones can leave before the rules
/// arrive: keep sending until one comes out with the rule applied.
async fn until_masked(server: &Server, reporter: &Reporter) {
    let started = Instant::now();
    while shipped_nickname(server, reporter, "ada").await != "********" {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the rule was never applied"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn fetched_rules_are_applied_to_what_is_sent() {
    let (server, url) = Server::start(vec![answer(200, Some("\"v1\""), MASK_NICKNAME)]).await;
    let reporter = Reporter::start(Client::new(&url, "secret-key"), config(&url));

    until_masked(&server, &reporter).await;

    let rows = server.rows();
    let last = rows.last().unwrap();
    assert_eq!(last["context"]["nickname"], "********");
    assert_eq!(last["context"]["plan"], "pro");
    assert_eq!(server.fetches()[0].api_key, "secret-key");
    assert_eq!(server.fetches()[0].if_none_match, None);
}

#[tokio::test]
async fn the_next_fetch_sends_the_etag_and_a_304_keeps_the_rules() {
    let (server, url) = Server::start(vec![
        answer(200, Some("\"v1\""), MASK_NICKNAME),
        answer(304, None, ""),
    ])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(&url));

    wait_until("two fetches", Duration::from_secs(5), || {
        server.fetches().len() >= 2
    })
    .await;

    assert_eq!(server.fetches()[1].if_none_match.as_deref(), Some("\"v1\""));
    until_masked(&server, &reporter).await;
}

#[tokio::test]
async fn new_rules_replace_the_old_ones() {
    let (server, url) = Server::start(vec![
        answer(200, Some("\"v1\""), MASK_NICKNAME),
        answer(200, Some("\"v2\""), NO_RULES),
    ])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(&url));

    until_masked(&server, &reporter).await;
    wait_until("the second answer", Duration::from_secs(5), || {
        server.fetches().len() >= 2
    })
    .await;
    // Let the worker swap the rules the second answer carried.
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(shipped_nickname(&server, &reporter, "ada").await, "ada");
}

#[tokio::test]
async fn a_failed_or_unreadable_fetch_keeps_the_last_good_rules() {
    let (server, url) = Server::start(vec![
        answer(200, Some("\"v1\""), MASK_NICKNAME),
        answer(500, None, r#"{"error":"boom"}"#),
        answer(200, Some("\"v2\""), "this is not json"),
        answer(200, Some("\"v3\""), r#"{"rules":"nope"}"#),
    ])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(&url));

    until_masked(&server, &reporter).await;
    wait_until("the bad answers", Duration::from_secs(8), || {
        server.fetches().len() >= 5
    })
    .await;

    assert_eq!(
        shipped_nickname(&server, &reporter, "ada").await,
        "********"
    );
}

#[tokio::test]
async fn a_timeout_keeps_the_last_good_rules_and_the_loop_goes_on() {
    let slow = Answer {
        delay: Duration::from_secs(10),
        ..answer(200, Some("\"v2\""), NO_RULES)
    };
    let (server, url) = Server::start(vec![answer(200, Some("\"v1\""), MASK_NICKNAME), slow]).await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(&url));

    until_masked(&server, &reporter).await;
    // The second request times out after two seconds, then the worker asks again.
    wait_until("a fetch after the timeout", Duration::from_secs(8), || {
        server.fetches().len() >= 3
    })
    .await;

    assert_eq!(
        shipped_nickname(&server, &reporter, "ada").await,
        "********"
    );
}

#[tokio::test]
async fn a_refusal_is_not_asked_again_for_a_while() {
    let (server, url) = Server::start(vec![answer(404, None, "{}")]).await;
    let fetching = tokio::spawn(rules::keep_fresh(
        Client::new(&url, "key"),
        format!("{url}/rules"),
        Arc::new(Rules::default()),
        Duration::from_millis(100),
    ));

    wait_until("the first fetch", Duration::from_secs(5), || {
        !server.fetches().is_empty()
    })
    .await;
    // A refresh is 100 ms here, a refusal waits six of them.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(server.fetches().len(), 1);

    wait_until("the retry", Duration::from_secs(5), || {
        server.fetches().len() >= 2
    })
    .await;
    fetching.abort();
}

#[tokio::test]
async fn a_zero_refresh_period_does_not_hammer_the_server() {
    let (server, url) = Server::start(vec![answer(200, Some("\"v1\""), MASK_NICKNAME)]).await;
    let config = Config {
        rules_refresh: Duration::ZERO,
        ..config(&url)
    };
    let reporter = Reporter::start(Client::new(&url, "key"), config);

    until_masked(&server, &reporter).await;
    tokio::time::sleep(Duration::from_millis(400)).await;

    assert_eq!(server.fetches().len(), 1);
}

#[tokio::test]
async fn an_oversized_answer_is_not_taken_for_rules() {
    let padding = "x".repeat(1_200_000);
    let big: &'static str =
        Box::leak(format!(r#"{{"rules":[],"pad":"{padding}"}}"#).into_boxed_str());
    let (server, url) = Server::start(vec![
        answer(200, Some("\"v1\""), MASK_NICKNAME),
        answer(200, Some("\"v2\""), big),
    ])
    .await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(&url));

    until_masked(&server, &reporter).await;
    wait_until("the big answer", Duration::from_secs(5), || {
        server.fetches().len() >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        shipped_nickname(&server, &reporter, "ada").await,
        "********"
    );
}

#[tokio::test]
async fn switched_off_it_never_calls_the_server() {
    let (server, url) = Server::start(vec![answer(200, Some("\"v1\""), MASK_NICKNAME)]).await;
    let config = Config {
        rules: false,
        ..config(&url)
    };
    let reporter = Reporter::start(Client::new(&url, "key"), config);

    assert_eq!(shipped_nickname(&server, &reporter, "ada").await, "ada");
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(server.fetches().is_empty());
    assert_eq!(shipped_nickname(&server, &reporter, "ada").await, "ada");
}

#[tokio::test]
async fn without_a_rules_address_nothing_is_fetched() {
    let (server, url) = Server::start(vec![answer(200, Some("\"v1\""), MASK_NICKNAME)]).await;
    let config = Config {
        rules_url: None,
        ..config(&url)
    };
    // The endpoint is not an `…/ingest` URL, so there is no address to derive.
    let reporter = Reporter::start(Client::new(&url, "key"), config);

    assert_eq!(shipped_nickname(&server, &reporter, "ada").await, "ada");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(server.fetches().is_empty());
}

#[tokio::test]
async fn logging_never_waits_for_a_slow_rules_server() {
    let slow = Answer {
        delay: Duration::from_secs(10),
        ..answer(200, Some("\"v1\""), MASK_NICKNAME)
    };
    let (server, url) = Server::start(vec![slow]).await;
    let reporter = Reporter::start(Client::new(&url, "key"), config(&url));

    let started = Instant::now();
    for _ in 0..500 {
        reporter.report(row("ada"));
    }
    assert!(started.elapsed() < Duration::from_millis(500));

    assert_eq!(reporter.flush(Duration::from_secs(5)).await, Some(0));
    // The rules never came, so the rows left as they were: the server applies them.
    assert_eq!(server.rows().len(), 500);
    assert_eq!(server.rows()[0]["context"]["nickname"], "ada");
}
