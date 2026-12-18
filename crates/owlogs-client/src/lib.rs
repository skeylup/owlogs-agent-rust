//! Client for the Owlogs ingest API.
//!
//! [`Client::send`] posts one gzipped batch and classifies the answer;
//! [`Pause`] tells the caller how long to wait before the next one.
//! [`reporter::Reporter`] batches and sends in the background, and
//! [`layer::OwlogsLayer`] (feature `tracing-layer`) ships `tracing` events,
//! which is how a Laravel Rust app plugs in. [`measure`] records named
//! durations in those rows.

#[cfg(feature = "tracing-layer")]
mod correlation;
#[cfg(feature = "laravel")]
pub mod laravel;
#[cfg(feature = "tracing-layer")]
pub mod layer;
#[cfg(feature = "tracing-layer")]
pub mod measure;
pub mod redact;
pub mod reporter;
pub mod rules;
pub mod spool;
pub mod stacktrace;
pub mod time;

pub use reporter::{Config, Defaults, Reporter};

use std::hash::{BuildHasher, RandomState};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use owlogs_protocol::{
    API_KEY_HEADER, BATCH_ID_HEADER, INGEST_PATH, IngestAccepted, IngestBatch, IngestError,
    LogRecord, MAX_LOGS_PER_REQUEST, error_code,
};

const QUOTA_PAUSE: Duration = Duration::from_secs(300);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("the batch could not be encoded: {0}")]
    Encode(#[from] std::io::Error),
    #[error("{status}: {error}")]
    Refused {
        status: u16,
        error: String,
        pause: Pause,
    },
}

/// How long to hold the next batches after a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// Drop this batch and keep sending (invalid batch or key).
    None,
    /// Retry later; the server is busy or rate limiting.
    RetryAfter(Duration),
    /// Quota or subscription problem: stop for a long while.
    Long(Duration),
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    endpoint: String,
    api_key: String,
}

impl Client {
    /// `base_url` is the Owlogs site, e.g. `https://owlogs.example.com`.
    pub fn new(base_url: &str, api_key: impl Into<String>) -> Self {
        Self::with_endpoint(
            format!("{}{INGEST_PATH}", base_url.trim_end_matches('/')),
            api_key,
        )
    }

    /// `endpoint` is the full ingest URL, as in the PHP agent's `OWLOGS_INGEST_URL`.
    pub fn with_endpoint(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            // A redirect must not carry the API key elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            http,
            endpoint: endpoint.into(),
            api_key: api_key.into(),
        }
    }

    /// Sends up to [`MAX_LOGS_PER_REQUEST`] rows; extra rows must go in another call.
    pub async fn send(&self, logs: Vec<LogRecord>) -> Result<IngestAccepted, SendError> {
        self.send_named(logs, &new_batch_id()).await
    }

    /// Sends a batch under `batch_id`. Send a batch again under the same id
    /// (after a timeout, a network error): the server stores it once.
    pub async fn send_named(
        &self,
        logs: Vec<LogRecord>,
        batch_id: &str,
    ) -> Result<IngestAccepted, SendError> {
        debug_assert!(logs.len() <= MAX_LOGS_PER_REQUEST);
        let body =
            gzip(&serde_json::to_vec(&IngestBatch { logs }).map_err(std::io::Error::other)?)?;

        let response = self
            .http
            .post(&self.endpoint)
            .header(API_KEY_HEADER, &self.api_key)
            .header(BATCH_ID_HEADER, batch_id)
            .header("content-type", "application/json")
            .header("content-encoding", "gzip")
            .body(body)
            .send()
            .await?;

        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| parse_retry_after(value.to_str().ok()?));
        let bytes = response.bytes().await?;

        if (200..300).contains(&status) {
            return Ok(serde_json::from_slice(&bytes).unwrap_or_default());
        }

        let error = serde_json::from_slice::<IngestError>(&bytes)
            .map(|body| body.error)
            .unwrap_or_default();
        let pause = pause_for(status, &error, retry_after);

        Err(SendError::Refused {
            status,
            error,
            pause,
        })
    }
}

/// A fresh batch id: 32 hex digits, random (the same rows twice are two batches).
pub fn new_batch_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    // RandomState is seeded randomly per process and per instance.
    let high = RandomState::new().hash_one(sequence);
    let low = RandomState::new().hash_one((sequence, std::process::id()));

    format!("{high:016x}{low:016x}")
}

/// Only quota and subscription errors justify a long pause; a plain 429 is a
/// rate limit (the PHP agent treated every 429 as an exhausted quota).
pub fn pause_for(status: u16, error: &str, retry_after: Option<Duration>) -> Pause {
    match (status, error) {
        (_, error_code::QUOTA_EXHAUSTED | error_code::SUBSCRIPTION_REQUIRED) => {
            Pause::Long(QUOTA_PAUSE)
        }
        // A rate limit, or a server or proxy failure (deploy, restart): retry.
        (429 | 500..=599, _) => Pause::RetryAfter(retry_after.unwrap_or(DEFAULT_RETRY_AFTER)),
        _ => Pause::None,
    }
}

/// `Retry-After` in seconds or as an HTTP date (a date in the past means now).
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = time::parse_http_date(value)?;
    Some(Duration::from_secs(
        u64::try_from(at - time::unix_now()).unwrap_or(0),
    ))
}

fn gzip(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes)?;
    encoder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exhausted_quota_pauses_for_a_long_while() {
        assert_eq!(
            pause_for(429, error_code::QUOTA_EXHAUSTED, None),
            Pause::Long(QUOTA_PAUSE)
        );
        assert_eq!(
            pause_for(403, error_code::SUBSCRIPTION_REQUIRED, None),
            Pause::Long(QUOTA_PAUSE)
        );
    }

    #[test]
    fn a_rate_limit_waits_only_for_retry_after() {
        let pause = pause_for(
            429,
            error_code::VOLUME_RATE_LIMIT,
            Some(Duration::from_secs(60)),
        );

        assert_eq!(pause, Pause::RetryAfter(Duration::from_secs(60)));
    }

    #[test]
    fn a_server_or_proxy_failure_is_retried() {
        for status in [500, 502, 503, 504] {
            assert_eq!(
                pause_for(status, "", None),
                Pause::RetryAfter(DEFAULT_RETRY_AFTER)
            );
        }
    }

    #[test]
    fn an_invalid_batch_is_dropped_without_pausing() {
        assert_eq!(pause_for(422, error_code::INVALID_BATCH, None), Pause::None);
    }

    #[test]
    fn batch_ids_are_hex_and_never_repeat() {
        let ids: std::collections::HashSet<String> = (0..1000).map(|_| new_batch_id()).collect();
        assert_eq!(ids.len(), 1000);
        assert!(
            ids.iter()
                .all(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        );
    }

    #[test]
    fn retry_after_takes_seconds_or_a_date() {
        assert_eq!(parse_retry_after(" 60 "), Some(Duration::from_secs(60)));
        assert_eq!(
            parse_retry_after("Tue, 29 Feb 2000 00:00:00 GMT"),
            Some(Duration::ZERO)
        );
        let soon = time::unix_now() + 120;
        let date = {
            let text = time::format_unix_millis(soon * 1000);
            // "Y-m-d H:i:s.v" → IMF-fixdate.
            let months = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let month: usize = text[5..7].parse().unwrap();
            format!(
                "Mon, {} {} {} {} GMT",
                &text[8..10],
                months[month - 1],
                &text[0..4],
                &text[11..19]
            )
        };
        let wait = parse_retry_after(&date).unwrap().as_secs();
        assert!((118..=120).contains(&wait), "{wait}");
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn the_endpoint_ignores_a_trailing_slash() {
        assert_eq!(
            Client::new("https://owlogs.test/", "k").endpoint,
            "https://owlogs.test/api/owlogs/ingest"
        );
    }
}
