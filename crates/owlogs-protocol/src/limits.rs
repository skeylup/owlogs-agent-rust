//! Column sizes of `log_entries`. The server shortens longer values; clients
//! shorten them before sending so that an older server, which refuses the
//! whole batch (422) for one value too long, keeps every row.

use crate::LogRecord;

pub const TRACE_ID: usize = 26;
pub const ORIGIN: usize = 16;
pub const CHANNEL: usize = 64;
pub const CALLER_FILE: usize = 512;
pub const CALLER_METHOD: usize = 255;
pub const URI: usize = 2048;
pub const HTTP_METHOD: usize = 8;
pub const ROUTE_NAME: usize = 255;
pub const ROUTE_ACTION: usize = 512;
pub const IP: usize = 45;
pub const USER_AGENT: usize = 512;
pub const APP_NAME: usize = 128;
pub const APP_ENV: usize = 32;
pub const APP_URL: usize = 512;
pub const GIT_SHA: usize = 16;
pub const JOB_CLASS: usize = 512;
pub const QUEUE_NAME: usize = 128;
pub const CONNECTION_NAME: usize = 64;
pub const RUNTIME: usize = 16;
pub const LEVEL_NAME: usize = 16;

/// The optional text columns of a row with their size, in characters.
pub fn text_columns(row: &mut LogRecord) -> [(&'static str, &mut Option<String>, usize); 21] {
    [
        ("trace_id", &mut row.trace_id, TRACE_ID),
        ("span_id", &mut row.span_id, TRACE_ID),
        ("parent_span_id", &mut row.parent_span_id, TRACE_ID),
        ("origin", &mut row.origin, ORIGIN),
        ("channel", &mut row.channel, CHANNEL),
        ("caller_file", &mut row.caller_file, CALLER_FILE),
        ("caller_method", &mut row.caller_method, CALLER_METHOD),
        ("uri", &mut row.uri, URI),
        ("http_method", &mut row.http_method, HTTP_METHOD),
        ("route_name", &mut row.route_name, ROUTE_NAME),
        ("route_action", &mut row.route_action, ROUTE_ACTION),
        ("ip", &mut row.ip, IP),
        ("user_agent", &mut row.user_agent, USER_AGENT),
        ("app_name", &mut row.app_name, APP_NAME),
        ("app_env", &mut row.app_env, APP_ENV),
        ("app_url", &mut row.app_url, APP_URL),
        ("git_sha", &mut row.git_sha, GIT_SHA),
        ("job_class", &mut row.job_class, JOB_CLASS),
        ("queue_name", &mut row.queue_name, QUEUE_NAME),
        ("connection_name", &mut row.connection_name, CONNECTION_NAME),
        ("runtime", &mut row.runtime, RUNTIME),
    ]
}

/// Cuts `text` to at most `max_bytes` bytes without splitting a character
/// (so it also fits `max_bytes` characters); `true` when cut.
pub fn cut_bytes(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Shortens every column of the row to its size, without a suffix.
pub fn fit_columns(row: &mut LogRecord) {
    for (_, value, limit) in text_columns(row) {
        if let Some(text) = value {
            cut_bytes(text, limit);
        }
    }
    cut_bytes(&mut row.level_name, LEVEL_NAME);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_on_a_character_boundary() {
        let mut text = "é".repeat(600);
        assert!(cut_bytes(&mut text, CALLER_FILE));
        assert_eq!(text.len(), CALLER_FILE);
        assert!(text.chars().all(|c| c == 'é'));

        let mut odd = format!("a{}", "é".repeat(600));
        assert!(cut_bytes(&mut odd, CALLER_FILE));
        assert_eq!(odd.len(), CALLER_FILE - 1);

        let mut short = "app/Foo.php".to_owned();
        assert!(!cut_bytes(&mut short, CALLER_FILE));
        assert_eq!(short, "app/Foo.php");
    }

    #[test]
    fn fits_every_column_of_a_row() {
        let mut row = LogRecord {
            caller_file: Some(format!("/var/www/{}.php", "a".repeat(700))),
            caller_method: Some("m".repeat(300)),
            user_agent: Some("u".repeat(513)),
            uri: Some("/ok".to_owned()),
            ..LogRecord::default()
        };
        fit_columns(&mut row);

        assert_eq!(row.caller_file.as_deref().map(str::len), Some(CALLER_FILE));
        assert_eq!(
            row.caller_method.as_deref().map(str::len),
            Some(CALLER_METHOD)
        );
        assert_eq!(row.user_agent.as_deref().map(str::len), Some(USER_AGENT));
        assert_eq!(row.uri.as_deref(), Some("/ok"));
    }
}
