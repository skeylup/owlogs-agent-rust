//! Named durations and checkpoints of a unit of work, as the PHP agent's
//! `Measure`: a request, a command, a scheduled task or a job (the spans
//! [`OwlogsLayer`](crate::layer::OwlogsLayer) sees).
//!
//! ```ignore
//! use owlogs_client::measure;
//! use serde_json::{Value, json};
//!
//! let pdf = measure::track("generate_pdf", Value::Null, || render(&order));
//! let answer = measure::track_async("call_api", json!({ "api": "stock" }), fetch()).await;
//! measure::checkpoint("cache_hit", json!({ "entry": "user:42" }));
//! ```
//!
//! **Outside a unit of work every function here does nothing** (the closures
//! and futures still run): no span of the four kinds around the call, no
//! `OwlogsLayer`, or a task spawned without its caller's span.
//!
//! Each row carries what was measured when it was logged, while that list is
//! at most 4096 bytes of JSON. When the outermost unit ends (its span closes),
//! the last of its own rows still waiting to be sent gets the whole list, and
//! the unit's duration when it has none; when they have all left and you
//! measured something, an `owlogs.measures` row carries them. A job run inside
//! another unit records into that unit.
//!
//! `meta` is a JSON object, or `Value::Null` for none. A label is cut at 200
//! characters, a `meta` over 4096 bytes of JSON becomes `{"truncated": true}`,
//! and a unit holds 100 [`start`]s not yet stopped: further ones are ignored.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing_subscriber::registry::{LookupSpan, Registry};

use crate::correlation::Execution;

/// Bytes of JSON the measures of one unit may take: the server empties a list
/// over 32 768, and the unit's own measure must still fit.
const MAX_BYTES: usize = 30_000;
/// Bytes of JSON over which a row no longer copies the list when it is logged:
/// only the unit's final row carries it then.
const MAX_ROW_BYTES: usize = 4_096;
/// Spans started and not yet stopped, per outermost unit.
const MAX_PENDING_STARTS: usize = 100;
/// Characters of a label.
const MAX_LABEL: usize = 200;
/// Bytes of JSON of one `meta`.
const MAX_META_BYTES: usize = 4_096;
/// Nested units whose rows the outermost one may still complete: the latest.
const MAX_NESTED_SPANS: usize = 1_000;

/// The measures of one outermost unit, shared with the units nested in it.
#[derive(Default)]
pub(crate) struct Recorded {
    list: Vec<Value>,
    bytes: usize,
    started: HashMap<String, (Instant, Value)>,
    /// The span ids of the units nested in this one.
    nested: VecDeque<String>,
    /// The application measured something itself.
    pub(crate) user: bool,
}

pub(crate) type Measures = Arc<Mutex<Recorded>>;

pub(crate) fn lock(measures: &Measures) -> MutexGuard<'_, Recorded> {
    measures.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn entry(label: &str, duration: Duration, meta: Value) -> Value {
    let millis = (duration.as_secs_f64() * 100_000.0).round() / 100.0;
    let meta = if meta.is_null() { json!({}) } else { meta };
    json!({ "label": label, "duration_ms": millis, "meta": meta })
}

fn capped_label(label: &str) -> &str {
    match label.char_indices().nth(MAX_LABEL) {
        Some((end, _)) => &label[..end],
        None => label,
    }
}

fn capped_meta(meta: Value) -> Value {
    if serde_json::to_vec(&meta).is_ok_and(|json| json.len() <= MAX_META_BYTES) {
        meta
    } else {
        json!({ "truncated": true })
    }
}

impl Recorded {
    /// Adds an entry unless the list is full.
    pub(crate) fn push(&mut self, entry: Value) {
        let bytes = serde_json::to_vec(&entry).map_or(MAX_BYTES, |json| json.len() + 1);
        if self.bytes + bytes <= MAX_BYTES {
            self.bytes += bytes;
            self.list.push(entry);
        }
    }

    /// Adds the outermost unit's own entry, which is small and always fits.
    pub(crate) fn push_last(&mut self, entry: Value) {
        self.list.push(entry);
    }

    /// The whole list, `None` while empty.
    pub(crate) fn all(&self) -> Option<Value> {
        (!self.list.is_empty()).then(|| Value::Array(self.list.clone()))
    }

    /// The list for a row being logged: `None` while empty, and once too long
    /// to be copied on every row.
    pub(crate) fn snapshot(&self) -> Option<Value> {
        // `bytes` counts a separator per entry: the brackets add one byte.
        if self.bytes < MAX_ROW_BYTES {
            self.all()
        } else {
            None
        }
    }

    pub(crate) fn add_nested(&mut self, span: String) {
        if self.nested.len() == MAX_NESTED_SPANS {
            self.nested.pop_front();
        }
        self.nested.push_back(span);
    }

    /// The span ids of the nested units.
    pub(crate) fn nested(&self) -> impl Iterator<Item = &String> {
        self.nested.iter()
    }
}

/// The measures of the innermost unit around the current span.
fn current() -> Option<Measures> {
    tracing::Span::current()
        .with_subscriber(|(id, dispatch)| {
            let span = dispatch.downcast_ref::<Registry>()?.span(id)?;
            let mut measures = None;
            for span in span.scope().from_root() {
                let mut extensions = span.extensions_mut();
                let id = crate::layer::own_id(&mut extensions);
                if let Some(execution) = extensions.get_mut::<Execution>() {
                    // A unit that logs nothing still needs its trace.
                    execution.link(span.name(), id.as_deref());
                    measures = Some(Arc::clone(&execution.measures));
                }
            }
            measures
        })
        .flatten()
}

fn record(measures: &Measures, label: &str, duration: Duration, meta: Value) {
    let mut recorded = lock(measures);
    recorded.user = true;
    recorded.push(entry(capped_label(label), duration, capped_meta(meta)));
}

/// Starts the span `label`, ended by [`stop`] in the same unit.
pub fn start(label: &str, meta: Value) {
    if let Some(measures) = current() {
        let label = capped_label(label);
        let meta = capped_meta(meta);
        let mut recorded = lock(&measures);
        if recorded.started.len() < MAX_PENDING_STARTS || recorded.started.contains_key(label) {
            recorded
                .started
                .insert(label.to_owned(), (Instant::now(), meta));
        }
    }
}

/// Records the span `label` and returns its duration, `None` when it was not
/// started. The keys of `meta` are added to those given to [`start`].
pub fn stop(label: &str, meta: Value) -> Option<Duration> {
    let measures = current()?;
    let (started, mut first) = lock(&measures).started.remove(capped_label(label))?;
    let duration = started.elapsed();
    match (&mut first, meta) {
        (Value::Object(first), Value::Object(more)) => first.extend(more),
        (first @ Value::Null, more) => *first = more,
        _ => {}
    }
    record(&measures, label, duration, first);
    Some(duration)
}

/// Records an instant, with no duration.
pub fn checkpoint(label: &str, meta: Value) {
    if let Some(measures) = current() {
        record(&measures, label, Duration::ZERO, meta);
    }
}

/// Records on drop, so that a panic, an early return or a cancelled future is
/// measured too.
struct Tracked<'a> {
    measures: Option<Measures>,
    label: &'a str,
    meta: Value,
    started: Instant,
}

impl<'a> Tracked<'a> {
    fn new(label: &'a str, meta: Value) -> Self {
        Self {
            measures: current(),
            label,
            meta,
            started: Instant::now(),
        }
    }
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        if let Some(measures) = &self.measures {
            let meta = std::mem::take(&mut self.meta);
            record(measures, self.label, self.started.elapsed(), meta);
        }
    }
}

/// Runs `work` and records how long it took.
pub fn track<T>(label: &str, meta: Value, work: impl FnOnce() -> T) -> T {
    let _tracked = Tracked::new(label, meta);
    work()
}

/// [`track`] for a future: the time from its first poll to its end.
pub async fn track_async<T>(label: &str, meta: Value, work: impl Future<Output = T>) -> T {
    let _tracked = Tracked::new(label, meta);
    work.await
}
