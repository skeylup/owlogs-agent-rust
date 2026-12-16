//! Runs the real `owlogs` binary against the fake server.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

mod common;

use common::{FakeOwlogs, Reply};

const VARIABLES: [&str; 10] = [
    "OWLOGS_ENABLED",
    "OWLOGS_INGEST_URL",
    "OWLOGS_API_KEY",
    "OWLOGS_BATCH_SIZE",
    "OWLOGS_SPOOL_DIR",
    "OWLOGS_GIT_SHA",
    "GIT_SHA",
    "APP_NAME",
    "APP_ENV",
    "APP_URL",
];

async fn owlogs(args: &[&str], env: Vec<(&'static str, String)>, input: &[u8]) -> Output {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    let input = input.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut command = Command::new(binary());
        for name in VARIABLES {
            command.env_remove(name);
        }
        let mut child = command
            .args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A run that stops on its arguments may close the pipe first.
        let _ = child.stdin.take().unwrap().write_all(&input);
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap()
}

fn configured(url: &str) -> Vec<(&'static str, String)> {
    vec![
        ("OWLOGS_INGEST_URL", format!("{url}/api/owlogs/ingest")),
        ("OWLOGS_API_KEY", "key".to_owned()),
    ]
}

/// Runs the binary with a fake server that answers `replies` first.
async fn against(replies: Vec<Reply>, args: &[&str], input: &[u8]) -> (Output, Vec<Value>) {
    let (fake, url) = FakeOwlogs::start(replies).await;
    let output = owlogs(args, configured(&url), input).await;
    (output, fake.rows())
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_arguments_exit_with_code_2() {
    for (args, expected) in [
        (&[][..], "usage:"),
        (&["send", "--level", "loud", "x"], "unknown level loud"),
        (&["send", "--level"], "--level needs a value"),
        (&["send", "--channel"], "--channel needs a value"),
    ] {
        let output = owlogs(args, Vec::new(), b"").await;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains(expected), "{}", stderr(&output));
    }
    for args in [&["send"][..], &["shout", "x"]] {
        let (output, rows) = against(vec![], args, b"").await;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("usage:"));
        assert!(rows.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_sent_when_unconfigured_or_disabled() {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let mut disabled = configured(&url);
    disabled.push(("OWLOGS_ENABLED", "off".to_owned()));
    let mut blank = configured(&url);
    blank[1].1 = "  ".to_owned();

    for env in [Vec::new(), disabled, blank] {
        let output = owlogs(&["send", "hello"], env, b"").await;
        assert_eq!(output.status.code(), Some(2));
        assert!(stderr(&output).contains("OWLOGS_INGEST_URL"));
    }
    assert!(fake.rows().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn send_takes_its_level_channel_and_the_environment() {
    let (fake, url) = FakeOwlogs::start(vec![]).await;
    let mut env = configured(&url);
    env.extend([
        ("APP_NAME", "shop".to_owned()),
        ("APP_ENV", "staging".to_owned()),
        ("APP_URL", "http://127.0.0.1/shop".to_owned()),
        ("GIT_SHA", "abc123".to_owned()),
        ("OWLOGS_ENABLED", "true".to_owned()),
        ("OWLOGS_BATCH_SIZE", "not a number".to_owned()),
    ]);

    let args = [
        "send",
        "--level",
        "WARN",
        "--channel",
        "deploy",
        "Deploy",
        "finished",
    ];
    let output = owlogs(&args, env, b"").await;

    assert!(output.status.success(), "{}", stderr(&output));
    let row = &fake.rows()[0];
    assert_eq!(row["message"], "Deploy finished");
    assert_eq!(row["level"], 300);
    assert_eq!(row["level_name"], "WARNING");
    assert_eq!(row["channel"], "deploy");
    assert_eq!(row["origin"], "cli");
    assert_eq!(row["app_name"], "shop");
    assert_eq!(row["app_env"], "staging");
    assert_eq!(row["app_url"], "http://127.0.0.1/shop");
    assert_eq!(row["git_sha"], "abc123");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_level_name_is_known() {
    for (name, number) in [
        ("debug", 100),
        ("info", 200),
        ("notice", 250),
        ("warning", 300),
        ("error", 400),
        ("critical", 500),
        ("alert", 550),
        ("emergency", 600),
    ] {
        let (_, rows) = against(vec![], &["send", "--level", name, "x"], b"").await;
        assert_eq!(rows[0]["level"], number, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pipe_sends_lines_and_reads_json_rows() {
    let input = concat!(
        "plain line\n",
        "\n",
        "   \n",
        r#"{"message":"full","level":500,"level_name":"CRITICAL","logged_at":"2026-12-13 10:00:00"}"#,
        "\n",
        r#"{"message":"bare","context":{"token":"abc"}}"#,
        "\r\n",
        r#"{"other":1}"#,
        "\n",
        "{not json\n",
    );
    let (output, rows) = against(vec![], &["pipe", "--level", "error"], input.as_bytes()).await;

    assert!(output.status.success(), "{}", stderr(&output));
    let messages: Vec<_> = rows.iter().map(|r| r["message"].clone()).collect();
    assert_eq!(
        messages,
        ["plain line", "full", "bare", r#"{"other":1}"#, "{not json"]
    );
    assert_eq!(rows[1]["level_name"], "CRITICAL");
    assert_eq!(rows[1]["logged_at"], "2026-12-13 10:00:00");
    assert_eq!(rows[2]["level_name"], "ERROR");
    assert_eq!(rows[2]["level"], 400);
    assert_eq!(rows[2]["context"], json!({"token": "********"}));
    assert!(
        rows[2]["logged_at"]
            .as_str()
            .is_some_and(|at| at.len() == 23)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pipe_goes_on_after_a_line_that_is_not_utf8() {
    let (output, rows) = against(vec![], &["pipe"], b"before\ncaf\xe9\nafter").await;

    assert!(output.status.success(), "{}", stderr(&output));
    let messages: Vec<_> = rows.iter().map(|r| r["message"].clone()).collect();
    assert_eq!(messages, ["before", "caf\u{fffd}", "after"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_dropped_or_left_over_make_the_command_fail() {
    let refused = (422, "", r#"{"error":"invalid_batch","message":"bad"}"#);
    let (output, _) = against(vec![refused], &["send", "x"], b"").await;
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("0 row(s) still pending, 1 dropped"));

    // The pause outlasts the 30 s flush, so it gives up at once.
    let busy = (
        503,
        "retry-after: 600\r\n",
        r#"{"error":"service_unavailable","message":"busy"}"#,
    );
    let (output, _) = against(vec![busy], &["send", "x"], b"").await;
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("1 row(s) still pending, 0 dropped"));
}

/// The binary under test. `env!("CARGO_BIN_EXE_…")` is baked at compile time and, with the
/// build dir shared between worktrees, can point at another (removed) worktree: the variable
/// Cargo sets when running the test wins, then the baked path, then this checkout's target dir.
fn binary() -> std::path::PathBuf {
    const NAME: &str = "owlogs";
    let runtime = std::env::var_os("CARGO_BIN_EXE_owlogs").map(std::path::PathBuf::from);
    let baked = Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_owlogs")));
    let local = std::env::var_os("CARGO_MANIFEST_DIR").map(|dir| {
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(&dir).join("../../target"));
        target.join("debug").join(NAME)
    });
    [runtime, baked, local]
        .into_iter()
        .flatten()
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("binary {NAME} not found; run cargo build first"))
}
