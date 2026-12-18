//! The workspace's interception rules (see `owlogs_protocol::rules`): fetched in the background
//! by a task of the reporter's worker, applied to each batch just before it is sent, so a value
//! the workspace does not want stored never leaves the application's server.
//!
//! Logging never waits for them: a row is queued as it is, and the worker applies whatever rules
//! it holds when it sends. A failed fetch (a 500, a timeout, a body that is not rules) keeps the
//! last good rules; a refusal (401, 403, 404, 410: an old server, a revoked key) is not asked
//! again for six refresh periods.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use owlogs_protocol::LogRecord;
use owlogs_protocol::rules::{HashPolicy, RuleSet, WireRule};
use serde::Deserialize;

use crate::Client;

/// The path the rules are served at, next to the ingest endpoint (`…/api/owlogs/ingest`).
const RULES_PATH: &str = "/rules";
const INGEST_SUFFIX: &str = "/ingest";
/// A fetch that takes longer is a failed fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest answer read: a workspace holds 100 rules at most.
const MAX_BODY_BYTES: usize = 1 << 20;
/// The shortest refresh period used, whatever `Config::rules_refresh` says: a period of zero
/// would ask the server in a loop.
pub const MIN_REFRESH: Duration = Duration::from_secs(1);
/// After a refusal the next try waits this many refresh periods (an hour by default).
const REFUSED_PERIODS: u32 = 6;
/// The first retry after a failure waits a tenth of the refresh period, then twice as long, up to
/// the refresh period itself.
const RETRY_DIVISOR: u32 = 10;

/// The rules in force, swapped whole when new ones arrive.
#[derive(Debug, Default)]
pub struct Rules {
    current: RwLock<Arc<RuleSet>>,
}

impl Rules {
    pub fn current(&self) -> Arc<RuleSet> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn replace(&self, rules: RuleSet) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(rules);
    }

    /// `batch` with the rules applied, ready to send; `batch` itself is left as it is (it may
    /// have to be sent again, or spooled).
    pub fn outgoing(&self, batch: &[LogRecord]) -> Vec<LogRecord> {
        let mut rows = batch.to_vec();
        let rules = self.current();
        if !rules.is_empty() {
            rows.iter_mut().for_each(|row| rules.apply(row));
        }

        rows
    }
}

#[derive(Deserialize)]
struct Body {
    rules: Vec<WireRule>,
}

/// What a fetch brought back.
#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    Changed {
        rules: Vec<WireRule>,
        etag: Option<String>,
    },
    NotModified,
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// 401, 403, 404, 410: this server does not serve rules to this key.
    Refused,
    /// Anything else: try again soon.
    Failed,
}

/// The URL the rules are fetched from: `rules_url` when the application sets one, else the
/// ingest URL with its `/ingest` replaced by `/rules`. `None` when there is neither.
pub fn rules_url(endpoint: &str, rules_url: Option<&str>) -> Option<String> {
    let url = match rules_url {
        Some(url) => url.trim().to_owned(),
        None => {
            let base = endpoint.trim_end_matches('/').strip_suffix(INGEST_SUFFIX)?;
            format!("{base}{RULES_PATH}")
        }
    };

    (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
}

impl Client {
    async fn fetch_rules(&self, url: &str, etag: Option<&str>) -> Result<Fetched, Failure> {
        let mut request = self
            .http
            .get(url)
            .header(owlogs_protocol::API_KEY_HEADER, &self.api_key)
            .header("accept", "application/json")
            .timeout(FETCH_TIMEOUT);
        if let Some(etag) = etag {
            request = request.header("if-none-match", etag);
        }
        let response = request.send().await.map_err(|_| Failure::Failed)?;

        match response.status().as_u16() {
            304 => Ok(Fetched::NotModified),
            200 => {
                let etag = response
                    .headers()
                    .get("etag")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let bytes = read_capped(response).await?;
                let body: Body = serde_json::from_slice(&bytes).map_err(|_| Failure::Failed)?;

                Ok(Fetched::Changed {
                    rules: body.rules,
                    etag,
                })
            }
            401 | 403 | 404 | 410 => Err(Failure::Refused),
            _ => Err(Failure::Failed),
        }
    }
}

/// The body of `response`, read chunk by chunk so an answer that is too big is never held whole.
async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, Failure> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err(Failure::Failed);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Failed)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(Failure::Failed);
        }
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

/// Fetches the rules now and then, for as long as it runs (the worker drops it with itself).
pub async fn keep_fresh(client: Client, url: String, rules: Arc<Rules>, refresh: Duration) {
    let mut etag: Option<String> = None;
    let mut failures: u32 = 0;
    loop {
        let wait = match client.fetch_rules(&url, etag.as_deref()).await {
            Ok(Fetched::NotModified) => {
                failures = 0;
                refresh
            }
            Ok(Fetched::Changed {
                rules: wire,
                etag: new,
            }) => {
                failures = 0;
                let (set, skipped) = RuleSet::from_wire(&wire, HashPolicy::Skip);
                if skipped > 0 {
                    tracing::debug!(target: "owlogs_client", skipped, "owlogs skipped rules this client does not know");
                }
                rules.replace(set);
                etag = new;
                refresh
            }
            Err(Failure::Refused) => {
                failures = 0;
                refresh.saturating_mul(REFUSED_PERIODS)
            }
            Err(Failure::Failed) => {
                failures = failures.saturating_add(1);
                let first = refresh / RETRY_DIVISOR;
                first
                    .saturating_mul(1u32 << failures.saturating_sub(1).min(4))
                    .min(refresh)
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Stops the fetching task with the worker that started it.
pub(crate) struct FetchTask(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for FetchTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rules_url_follows_the_ingest_url() {
        assert_eq!(
            rules_url("https://www.owlogs.com/api/owlogs/ingest", None).as_deref(),
            Some("https://www.owlogs.com/api/owlogs/rules")
        );
        assert_eq!(
            rules_url("http://localhost:8000/api/owlogs/ingest/", None).as_deref(),
            Some("http://localhost:8000/api/owlogs/rules")
        );
        assert_eq!(rules_url("https://example.test/somewhere", None), None);
        assert_eq!(
            rules_url(
                "https://example.test/somewhere",
                Some("https://example.test/r")
            )
            .as_deref(),
            Some("https://example.test/r")
        );
        assert_eq!(
            rules_url(
                "https://example.test/api/owlogs/ingest",
                Some("file:///etc")
            ),
            None
        );
    }
}
