//! Wire format of `POST /api/owlogs/ingest`.
//!
//! Mirrors the payload the PHP agent (`skeylup/owlogs-agent-php`) sends today, so the
//! Rust server accepts existing sites unchanged. `runtime` and `frames` are new,
//! optional fields for non-PHP clients.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod limits;
pub mod redaction;
pub mod rules;
mod validation;

pub use validation::{RowError, validate_row};

pub const INGEST_PATH: &str = "/api/owlogs/ingest";
pub const API_KEY_HEADER: &str = "X-Api-Key";
/// Names a batch so that a batch sent again (after a timeout, a cancelled
/// send) is stored once. Agents send a hash of the batch's rows.
pub const BATCH_ID_HEADER: &str = "X-Owlogs-Batch-Id";
/// Longest batch id the server accepts; a longer or odd one is ignored.
pub const MAX_BATCH_ID_LEN: usize = 128;
pub const MAX_LOGS_PER_REQUEST: usize = 500;
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestBatch {
    pub logs: Vec<LogRecord>,
}

/// One log row. Every field the PHP agent may send is listed; unknown fields are
/// ignored so newer agents never break an older server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogRecord {
    pub message: String,
    pub level: i32,
    pub level_name: String,
    pub logged_at: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suppressed_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_at: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stacktrace: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_line: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_method: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_input: Option<Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_attempt: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_mb: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breadcrumbs: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_props: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measures: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,

    /// Emitting runtime, e.g. `php` or `rust`. Absent means `php` (existing agents).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Structured stack frames, preferred over parsing `stacktrace` when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<Vec<Frame>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Frame {
    pub file: Option<String>,
    pub line: Option<i64>,
    pub function: Option<String>,
    /// `true` for the application's own code, `false` for dependencies.
    pub in_app: bool,
}

impl LogRecord {
    pub fn runtime(&self) -> &str {
        self.runtime.as_deref().unwrap_or("php")
    }
}

/// Body of a `202 Accepted` answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IngestAccepted {
    pub accepted: usize,
    #[serde(default)]
    pub buffered: usize,
    /// Rows dropped because they were invalid (the rest of the batch is kept).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<RowError>,
    /// The server had already stored this batch (same batch id): nothing new was kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub duplicate: bool,
}

/// Body of every error answer (`401`, `403`, `413`, `422`, `429`, `503`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestError {
    pub error: String,
    pub message: String,
}

/// Error codes a client must tell apart: only `quota_exhausted` and
/// `subscription_required` justify a long pause.
pub mod error_code {
    pub const INVALID_KEY: &str = "invalid_api_key";
    pub const QUOTA_EXHAUSTED: &str = "quota_exhausted";
    pub const SUBSCRIPTION_REQUIRED: &str = "subscription_required";
    pub const VOLUME_RATE_LIMIT: &str = "volume_rate_limit";
    /// Too many invalid keys sent from the same address: wait `Retry-After`.
    pub const TOO_MANY_FAILED_KEYS: &str = "too_many_failed_keys";
    pub const BACK_PRESSURE: &str = "back_pressure";
    pub const INVALID_BATCH: &str = "invalid_batch";
    pub const SERVICE_UNAVAILABLE: &str = "service_unavailable";
}
