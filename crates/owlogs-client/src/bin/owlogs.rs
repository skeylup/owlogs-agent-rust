//! `owlogs`: send logs from a shell.
//!
//! ```text
//! owlogs send [--level error] [--channel deploy] Deploy finished
//! tail -F storage/app.log | owlogs pipe [--level info] [--channel app]
//! ```
//!
//! `pipe` sends each line; a line that is a JSON object with a `message` is
//! read as a full row. Needs `OWLOGS_INGEST_URL` and `OWLOGS_API_KEY`
//! (plus `APP_NAME`, `APP_ENV`, `APP_URL`, `OWLOGS_GIT_SHA` if set).

use std::io::BufRead;
use std::process::ExitCode;
use std::time::Duration;

use owlogs_client::Reporter;
use owlogs_protocol::LogRecord;

const USAGE: &str = "usage: owlogs send [--level LEVEL] [--channel NAME] MESSAGE...
       owlogs pipe [--level LEVEL] [--channel NAME]
LEVEL: debug, info, notice, warning, error, critical, alert, emergency";
const FLUSH_TIMEOUT: Duration = Duration::from_secs(30);

struct Options {
    level: (i32, &'static str),
    channel: Option<String>,
    words: Vec<String>,
}

fn level(name: &str) -> Option<(i32, &'static str)> {
    Some(match name.to_ascii_lowercase().as_str() {
        "debug" => (100, "DEBUG"),
        "info" => (200, "INFO"),
        "notice" => (250, "NOTICE"),
        "warning" | "warn" => (300, "WARNING"),
        "error" => (400, "ERROR"),
        "critical" => (500, "CRITICAL"),
        "alert" => (550, "ALERT"),
        "emergency" => (600, "EMERGENCY"),
        _ => return None,
    })
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        level: (200, "INFO"),
        channel: None,
        words: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--level" => {
                let name = args.next().ok_or("--level needs a value")?;
                options.level = level(name).ok_or_else(|| format!("unknown level {name}"))?;
            }
            "--channel" => {
                options.channel = Some(args.next().ok_or("--channel needs a value")?.clone())
            }
            _ => options.words.push(arg.clone()),
        }
    }
    Ok(options)
}

fn record(message: String, options: &Options) -> LogRecord {
    LogRecord {
        message,
        level: options.level.0,
        level_name: options.level.1.to_owned(),
        logged_at: owlogs_client::time::now_utc(),
        channel: options.channel.clone(),
        origin: Some("cli".to_owned()),
        ..LogRecord::default()
    }
}

fn from_line(line: String, options: &Options) -> LogRecord {
    if line.trim_start().starts_with('{')
        && let Ok(mut parsed) = serde_json::from_str::<LogRecord>(&line)
        && !parsed.message.is_empty()
    {
        if parsed.level_name.is_empty() {
            parsed.level = options.level.0;
            parsed.level_name = options.level.1.to_owned();
        }
        if parsed.logged_at.is_empty() {
            parsed.logged_at = owlogs_client::time::now_utc();
        }
        return parsed;
    }
    record(line, options)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let options = match parse(rest) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cannot start: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(async move {
        let Some(reporter) = Reporter::from_env() else {
            eprintln!("set OWLOGS_INGEST_URL and OWLOGS_API_KEY (or OWLOGS_ENABLED is off)");
            return ExitCode::from(2);
        };

        match command.as_str() {
            "send" if !options.words.is_empty() => {
                reporter.report(record(options.words.join(" "), &options));
            }
            "pipe" => {
                let (lines, mut receiver) = tokio::sync::mpsc::channel::<String>(1024);
                std::thread::spawn(move || {
                    // Bytes, not `lines()`: one line that is not UTF-8 must not end the pipe.
                    for line in std::io::stdin().lock().split(b'\n').map_while(Result::ok) {
                        let line = String::from_utf8_lossy(&line);
                        let line = line.strip_suffix('\r').unwrap_or(&line).to_owned();
                        if !line.trim().is_empty() && lines.blocking_send(line).is_err() {
                            break;
                        }
                    }
                });
                while let Some(line) = receiver.recv().await {
                    reporter.report_async(from_line(line, &options)).await;
                }
            }
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }

        let pending = reporter.flush(FLUSH_TIMEOUT).await;
        let dropped = reporter
            .stats()
            .dropped
            .load(std::sync::atomic::Ordering::Relaxed);
        match pending {
            Some(0) if dropped == 0 => {}
            Some(pending) => {
                eprintln!("owlogs: {pending} row(s) still pending, {dropped} dropped");
                return ExitCode::FAILURE;
            }
            None => {
                eprintln!("owlogs: delivery did not finish in time");
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    })
}
