//! Stack traces in the text layout the PHP agent sends, so the server's issue
//! detection groups Rust errors the same way:
//!
//! ```text
//! app\http\handlers\ReportError: the report couldn't be read
//! in src/http/handlers/reports.rs:42
//! #0 src/http/handlers/reports.rs(42): app::http::handlers::reports::show
//! #1 [internal function]: tokio::runtime::task::raw::poll
//! ```
//!
//! Dependency and standard library frames are written as `[internal function]`
//! so they never count as application frames.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt::Write;

use owlogs_protocol::Frame;

const MAX_FRAMES: usize = 50;

/// `core::io::error::Error` → `core\io\error\Error`: the server reads the
/// header's first token as a PHP-style class name.
pub fn class_name(type_name: &str) -> String {
    let name = type_name.split('<').next().unwrap_or(type_name).trim();
    if name.is_empty() {
        return "Error".to_owned();
    }
    name.replace("::", "\\")
}

/// `src/a.rs:42:31` → (`src/a.rs`, 42).
pub fn split_location(location: &str) -> Option<(&str, i64)> {
    let mut parts = location.rsplitn(3, ':');
    let last = parts.next()?;
    let middle = parts.next()?;
    match (parts.next(), middle.parse::<i64>(), last.parse::<i64>()) {
        (Some(file), Ok(line), Ok(_column)) => Some((file, line)),
        (None, _, Ok(line)) => Some((middle, line)),
        (Some(file), Err(_), Ok(line)) => Some((
            location.strip_suffix(&format!(":{line}")).unwrap_or(file),
            line,
        )),
        _ => None,
    }
}

/// A frame of the application itself, not of the standard library or a
/// dependency fetched by Cargo.
pub fn is_app_file(file: &str) -> bool {
    !(file.starts_with("/rustc/")
        || file.contains("/.cargo/registry/")
        || file.contains("/.cargo/git/")
        || file.contains("/library/std/")
        || file.contains("/library/core/")
        || file.contains("/library/alloc/"))
}

/// Parses `Backtrace`'s text into frames (the standard library has no stable
/// frame API).
pub fn backtrace_frames(backtrace: &Backtrace) -> Vec<Frame> {
    if backtrace.status() != BacktraceStatus::Captured {
        return Vec::new();
    }
    parse_backtrace(&backtrace.to_string())
}

pub fn parse_backtrace(text: &str) -> Vec<Frame> {
    let mut frames: Vec<Frame> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(location) = trimmed.strip_prefix("at ") {
            if let Some(frame) = frames.last_mut()
                && frame.file.is_none()
                && let Some((file, line)) = split_location(location)
            {
                frame.in_app = is_app_file(file);
                frame.file = Some(file.to_owned());
                frame.line = Some(line);
            }
            continue;
        }
        let Some((index, function)) = trimmed.split_once(": ") else {
            continue;
        };
        if index.parse::<usize>().is_err() {
            continue;
        }
        let function = strip_hash(function);
        if is_capture_machinery(function) {
            continue;
        }
        frames.push(Frame {
            function: Some(function.to_owned()),
            ..Frame::default()
        });
        if frames.len() >= MAX_FRAMES {
            break;
        }
    }
    frames
}

/// `app::show::h1a2b3c4d5e6f7a8b` → `app::show`.
fn strip_hash(function: &str) -> &str {
    match function.rsplit_once("::h") {
        Some((head, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            head
        }
        _ => function,
    }
}

fn is_capture_machinery(function: &str) -> bool {
    function.starts_with("std::backtrace")
        || function.starts_with("std::backtrace_rs")
        || function.starts_with("owlogs_client::")
        || function.starts_with("tracing_core::")
        || function.starts_with("tracing_subscriber::")
        || function.starts_with("<tracing_subscriber::")
}

/// Builds the text stack trace: header, throw site, then the frames.
pub fn format(class: &str, message: &str, origin: Option<(&str, i64)>, frames: &[Frame]) -> String {
    let mut text = String::new();
    let first_line = message.lines().next().unwrap_or_default();
    let _ = write!(text, "{}: {first_line}", class_name(class));

    let origin = origin.or_else(|| {
        frames
            .iter()
            .find(|frame| frame.in_app)
            .and_then(|frame| Some((frame.file.as_deref()?, frame.line?)))
    });
    if let Some((file, line)) = origin {
        let _ = write!(text, "\nin {file}:{line}");
    }

    for (index, frame) in frames.iter().enumerate() {
        let function = frame.function.as_deref().unwrap_or("{closure}");
        match (frame.in_app, frame.file.as_deref(), frame.line) {
            (true, Some(file), Some(line)) => {
                let _ = write!(text, "\n#{index} {file}({line}): {function}");
            }
            _ => {
                let _ = write!(text, "\n#{index} [internal function]: {function}");
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACKTRACE: &str = "   0: std::backtrace_rs::backtrace::libunwind::trace
             at /rustc/abc/library/std/src/../../backtrace/src/backtrace/libunwind.rs:117:9
   1: std::backtrace::Backtrace::create
             at /rustc/abc/library/std/src/backtrace.rs:331:13
   2: app::http::handlers::reports::show::h0123456789abcdef
             at ./src/http/handlers/reports.rs:42:9
   3: tokio::runtime::task::raw::poll
             at /home/me/.cargo/registry/src/index.crates.io-1/tokio-1.0.0/src/runtime/task/raw.rs:255:5
   4: main
";

    #[test]
    fn parses_a_std_backtrace() {
        let frames = parse_backtrace(BACKTRACE);
        assert_eq!(frames.len(), 3);
        assert_eq!(
            frames[0].function.as_deref(),
            Some("app::http::handlers::reports::show")
        );
        assert_eq!(
            frames[0].file.as_deref(),
            Some("./src/http/handlers/reports.rs")
        );
        assert_eq!(frames[0].line, Some(42));
        assert!(frames[0].in_app);
        assert!(!frames[1].in_app);
        assert_eq!(frames[2].file, None);
    }

    #[test]
    fn formats_like_the_php_agent() {
        let frames = parse_backtrace(BACKTRACE);
        let text = format(
            "app::errors::ReportError",
            "the report couldn't be read\nmore",
            None,
            &frames,
        );
        assert_eq!(
            text,
            "app\\errors\\ReportError: the report couldn't be read
in ./src/http/handlers/reports.rs:42
#0 ./src/http/handlers/reports.rs(42): app::http::handlers::reports::show
#1 [internal function]: tokio::runtime::task::raw::poll
#2 [internal function]: main"
        );
    }

    #[test]
    fn splits_locations_with_or_without_a_column() {
        assert_eq!(split_location("src/a.rs:42:31"), Some(("src/a.rs", 42)));
        assert_eq!(split_location("src/a.rs:42"), Some(("src/a.rs", 42)));
        assert_eq!(split_location("src/a.rs"), None);
    }

    #[test]
    fn class_names_use_backslashes() {
        assert_eq!(
            class_name("core::io::error::Error"),
            "core\\io\\error\\Error"
        );
        assert_eq!(
            class_name("alloc::boxed::Box<dyn Error>"),
            "alloc\\boxed\\Box"
        );
    }

    #[test]
    fn a_type_without_a_name_is_an_error() {
        assert_eq!(class_name(""), "Error");
        assert_eq!(class_name("<T as Trait>::Error"), "Error");
    }

    #[test]
    fn a_path_holding_a_colon_keeps_it() {
        assert_eq!(split_location("C:/a.rs:12"), Some(("C:/a.rs", 12)));
        assert_eq!(split_location("src/a.rs:x"), None);
        assert_eq!(split_location("a:b:c"), None);
    }

    #[test]
    fn dependencies_are_not_application_files() {
        for file in [
            "/rustc/abc/library/std/src/rt.rs",
            "/home/me/.cargo/git/checkouts/x/src/lib.rs",
            "/toolchain/library/core/src/ops.rs",
            "/toolchain/library/alloc/src/boxed.rs",
            "/toolchain/library/std/src/rt.rs",
        ] {
            assert!(!is_app_file(file), "{file}");
        }
        assert!(is_app_file("./src/main.rs"));
    }

    #[test]
    fn a_disabled_backtrace_has_no_frames() {
        assert!(backtrace_frames(&Backtrace::disabled()).is_empty());
    }

    #[test]
    fn odd_lines_are_ignored_and_the_frames_are_bounded() {
        let mut text = "disabled backtrace\n  at src/orphan.rs:1:1\n  x: not_a_frame\n".to_owned();
        for index in 0..80 {
            let _ = writeln!(text, "  {index}: app::f\n             at nowhere");
        }
        let frames = parse_backtrace(&text);
        assert_eq!(frames.len(), MAX_FRAMES);
        assert!(frames.iter().all(|frame| frame.file.is_none()));
    }

    #[test]
    fn a_frame_without_a_name_or_a_line_is_still_listed() {
        let frames = [
            Frame {
                file: Some("src/a.rs".to_owned()),
                line: Some(3),
                in_app: true,
                ..Frame::default()
            },
            Frame {
                in_app: true,
                ..Frame::default()
            },
        ];
        assert_eq!(
            format("Oops", "", None, &frames),
            "Oops: \nin src/a.rs:3\n#0 src/a.rs(3): {closure}\n#1 [internal function]: {closure}"
        );
    }
}
