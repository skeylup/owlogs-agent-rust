//! Background sender: [`Reporter::report`] never blocks nor fails; a task
//! batches the rows, sends them, retries on network errors and honours the
//! server's pauses (`Retry-After`, quota).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use std::path::PathBuf;

use owlogs_protocol::{LogRecord, MAX_LOGS_PER_REQUEST, limits};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};

use crate::spool::Spool;
use crate::{Client, Pause, SendError, redact};

const PAYLOAD_TOO_LARGE: u16 = 413;

const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Upper bound of any pause, whatever `Retry-After` says.
const MAX_PAUSE: Duration = Duration::from_secs(3600);
/// Bounds of the flush interval: Tokio panics on zero and on overflow.
const MIN_FLUSH_INTERVAL: Duration = Duration::from_millis(10);
const MAX_FLUSH_INTERVAL: Duration = Duration::from_secs(86_400);
/// Longest wait of one flush, so that its deadline cannot overflow.
const MAX_FLUSH: Duration = Duration::from_secs(365 * 86_400);

/// Values stamped on every row that does not set them itself.
#[derive(Debug, Clone, Default)]
pub struct Defaults {
    pub app_name: Option<String>,
    pub app_env: Option<String>,
    pub app_url: Option<String>,
    pub git_sha: Option<String>,
}

impl Defaults {
    /// Reads `APP_NAME`, `APP_ENV`, `APP_URL` and `OWLOGS_GIT_SHA` (or `GIT_SHA`).
    pub fn from_env() -> Self {
        let read = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        Self {
            app_name: read("APP_NAME"),
            app_env: read("APP_ENV"),
            app_url: read("APP_URL"),
            git_sha: read("OWLOGS_GIT_SHA").or_else(|| read("GIT_SHA")),
        }
    }

    fn apply(&self, record: &mut LogRecord) {
        let fill = |slot: &mut Option<String>, value: &Option<String>| {
            if slot.is_none() {
                slot.clone_from(value);
            }
        };
        fill(&mut record.app_name, &self.app_name);
        fill(&mut record.app_env, &self.app_env);
        fill(&mut record.app_url, &self.app_url);
        fill(&mut record.git_sha, &self.git_sha);
        if record.runtime.is_none() {
            record.runtime = Some("rust".to_owned());
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Rows per request, at most [`MAX_LOGS_PER_REQUEST`].
    pub batch_size: usize,
    /// A partial batch is sent after this delay.
    pub flush_interval: Duration,
    /// Rows kept while the server cannot take them; the oldest go first.
    pub max_buffer: usize,
    /// Attempts for a batch that fails on the network.
    pub max_attempts: u32,
    pub defaults: Defaults,
    /// Folder where batches the network kept refusing, and the rows left at
    /// shutdown, are kept and sent again later. Off when `None`.
    pub spool_dir: Option<PathBuf>,
    /// Key patterns whose values are hidden before a row is queued; see
    /// [`redact::DEFAULT_KEYS`]. An empty list turns redaction off.
    pub redact_keys: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            batch_size: 100,
            flush_interval: Duration::from_secs(2),
            max_buffer: 10_000,
            max_attempts: 5,
            defaults: Defaults::default(),
            spool_dir: None,
            redact_keys: redact::DEFAULT_KEYS.map(str::to_owned).to_vec(),
        }
    }
}

enum Command {
    Log(Box<LogRecord>),
    /// A unit of work ended: see [`Worker::finish`].
    #[cfg(feature = "tracing-layer")]
    Finish(Box<Finished>),
    Flush(oneshot::Sender<usize>, Instant),
}

/// The end of an outermost unit of work.
#[cfg(feature = "tracing-layer")]
struct Finished {
    /// The final measures and duration, under the unit's trace and span.
    row: LogRecord,
    /// The span ids of the units nested in it: their rows are its own too.
    nested: Vec<String>,
    /// `row` is sent when none of the unit's rows is left to complete.
    alone: bool,
}

/// Counters, readable at any time.
#[derive(Debug, Default)]
pub struct Stats {
    pub sent: AtomicU64,
    pub dropped: AtomicU64,
}

#[derive(Clone)]
pub struct Reporter {
    commands: mpsc::Sender<Command>,
    stats: Arc<Stats>,
    redact_keys: Arc<[String]>,
}

impl Reporter {
    /// Starts the background task on the current Tokio runtime.
    pub fn start(client: Client, mut config: Config) -> Self {
        // Out of range settings must not panic the application.
        config.max_buffer = config.max_buffer.clamp(1, Semaphore::MAX_PERMITS);
        config.flush_interval = config
            .flush_interval
            .clamp(MIN_FLUSH_INTERVAL, MAX_FLUSH_INTERVAL);
        let (commands, receiver) = mpsc::channel(config.max_buffer);
        let stats = Arc::new(Stats::default());
        let redact_keys: Arc<[String]> = config.redact_keys.clone().into();
        let batch_size = config.batch_size.clamp(1, MAX_LOGS_PER_REQUEST);
        let worker = Worker {
            client,
            batch_size,
            next_size: batch_size,
            spool: config.spool_dir.as_deref().map(Spool::new),
            config,
            buffer: VecDeque::new(),
            paused_until: None,
            attempts: 0,
            stats: Arc::clone(&stats),
            unsent: None,
        };
        tokio::spawn(worker.run(receiver));
        Self {
            commands,
            stats,
            redact_keys,
        }
    }

    /// Starts a reporter configured like the PHP agent: `OWLOGS_API_KEY`,
    /// `OWLOGS_INGEST_URL` (full URL), optional `OWLOGS_ENABLED` and
    /// `OWLOGS_BATCH_SIZE`. `None` when disabled or not configured.
    pub fn from_env() -> Option<Self> {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        };
        if read("OWLOGS_ENABLED")
            .is_some_and(|value| matches!(value.as_str(), "false" | "0" | "off" | "no"))
        {
            return None;
        }
        let client = Client::with_endpoint(read("OWLOGS_INGEST_URL")?, read("OWLOGS_API_KEY")?);
        let mut config = Config {
            defaults: Defaults::from_env(),
            ..Config::default()
        };
        if let Some(size) = read("OWLOGS_BATCH_SIZE").and_then(|value| value.parse().ok()) {
            config.batch_size = size;
        }
        config.spool_dir = read("OWLOGS_SPOOL_DIR").map(PathBuf::from);
        Some(Self::start(client, config))
    }

    /// Queues a row. When the queue is full the row is dropped and counted.
    pub fn report(&self, mut record: LogRecord) {
        redact::redact(&mut record, &self.redact_keys);
        if self
            .commands
            .try_send(Command::Log(Box::new(record)))
            .is_err()
        {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Queues a row, waiting for room in the queue instead of dropping it
    /// (for producers that can slow down, such as a pipe).
    pub async fn report_async(&self, mut record: LogRecord) {
        redact::redact(&mut record, &self.redact_keys);
        if self
            .commands
            .send(Command::Log(Box::new(record)))
            .await
            .is_err()
        {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Hands the final measures of a unit of work to the worker: see
    /// [`Finished`].
    #[cfg(feature = "tracing-layer")]
    pub(crate) fn finish(&self, mut row: LogRecord, nested: Vec<String>, alone: bool) {
        redact::redact(&mut row, &self.redact_keys);
        let finished = Finished { row, nested, alone };
        if self
            .commands
            .try_send(Command::Finish(Box::new(finished)))
            .is_err()
            && alone
        {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Sends everything queued, waiting out pauses and network retries until
    /// `timeout`. Returns the rows still not delivered, or `None` when the
    /// worker did not answer in time.
    pub async fn flush(&self, timeout: Duration) -> Option<usize> {
        let deadline = Instant::now() + timeout.min(MAX_FLUSH);
        let (done, wait) = oneshot::channel();
        tokio::time::timeout(timeout, async {
            self.commands
                .send(Command::Flush(done, deadline))
                .await
                .ok()?;
            wait.await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }
}

struct Worker {
    client: Client,
    config: Config,
    batch_size: usize,
    /// Rows of the next request: halved after a 413, back to `batch_size` after a success.
    next_size: usize,
    spool: Option<Spool>,
    buffer: VecDeque<LogRecord>,
    paused_until: Option<Instant>,
    attempts: u32,
    stats: Arc<Stats>,
    /// Rows and id of the batch put back at the head of the buffer: it is sent
    /// again as it was, under the same id, since the server may have stored it.
    unsent: Option<(usize, String)>,
}

impl Worker {
    async fn run(mut self, mut receiver: mpsc::Receiver<Command>) {
        let mut ticker = tokio::time::interval(self.config.flush_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        self.replay_spool();

        loop {
            tokio::select! {
                command = receiver.recv() => match command {
                    Some(Command::Log(record)) => {
                        self.push(*record);
                        self.send_full_batches().await;
                    }
                    #[cfg(feature = "tracing-layer")]
                    Some(Command::Finish(finished)) => {
                        self.finish(*finished);
                        self.send_full_batches().await;
                    }
                    Some(Command::Flush(done, deadline)) => {
                        let mut waiters = vec![done];
                        while let Ok(command) = receiver.try_recv() {
                            match command {
                                Command::Log(record) => self.push(*record),
                                #[cfg(feature = "tracing-layer")]
                                Command::Finish(finished) => self.finish(*finished),
                                Command::Flush(done, _) => waiters.push(done),
                            }
                        }
                        self.flush_until(deadline).await;
                        let pending = self.buffer.len();
                        for done in waiters {
                            let _ = done.send(pending);
                        }
                    }
                    None => {
                        self.send_while(|worker| !worker.buffer.is_empty()).await;
                        let left: Vec<LogRecord> = self.buffer.drain(..).collect();
                        self.spool_or_drop(left, 0, "shutdown");
                        return;
                    }
                },
                _ = ticker.tick() => {
                    self.send_while(|worker| !worker.buffer.is_empty()).await;
                }
            }
        }
    }

    fn push(&mut self, mut record: LogRecord) {
        self.config.defaults.apply(&mut record);
        limits::fit_columns(&mut record);
        if self.buffer.len() >= self.config.max_buffer {
            // The batch put back loses a row: it is a new batch now.
            self.unsent = None;
            self.buffer.pop_front();
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.buffer.push_back(record);
    }

    /// Completes the unit's last row still waiting with the final measures
    /// and, if it has none, the duration; else sends the unit's own if it may.
    /// Its rows are those of its trace logged under its span or a nested one:
    /// other units may share the trace.
    #[cfg(feature = "tracing-layer")]
    fn finish(&mut self, finished: Finished) {
        let Finished {
            mut row,
            nested,
            alone,
        } = finished;
        // As the waiting rows were, so that their traces compare.
        limits::fit_columns(&mut row);
        // The server may have stored the batch put back: it goes again as it was.
        let sent = self.unsent.as_ref().map_or(0, |(count, _)| *count);
        let last = self.buffer.iter_mut().skip(sent).rev().find(|waiting| {
            waiting.trace_id == row.trace_id
                && waiting
                    .span_id
                    .as_ref()
                    .is_some_and(|span| row.span_id.as_ref() == Some(span) || nested.contains(span))
        });
        match last {
            Some(last) => {
                last.measures = row.measures;
                last.duration_ms = last.duration_ms.or(row.duration_ms);
            }
            None if alone => self.push(row),
            None => {}
        }
    }

    async fn send_full_batches(&mut self) {
        if self.buffer.len() >= self.batch_size {
            self.send_while(|worker| worker.buffer.len() >= worker.batch_size)
                .await;
        }
    }

    fn paused(&mut self) -> bool {
        match self.paused_until {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                self.paused_until = None;
                false
            }
            None => false,
        }
    }

    /// Sends until the buffer is empty, sleeping through pauses that end
    /// before `deadline`.
    async fn flush_until(&mut self, deadline: Instant) {
        loop {
            self.send_while(|worker| !worker.buffer.is_empty()).await;
            if self.buffer.is_empty() {
                return;
            }
            match self.paused_until {
                Some(until) if until <= deadline => tokio::time::sleep_until(until).await,
                _ => return,
            }
        }
    }

    async fn send_while(&mut self, mut more: impl FnMut(&Self) -> bool) {
        while more(self) && !self.paused() {
            if !self.send_one().await {
                return;
            }
        }
    }

    /// Sends one batch; `false` when sending must stop for now.
    async fn send_one(&mut self) -> bool {
        let (count, id) = match self.unsent.take() {
            Some((count, id)) => (count.min(self.buffer.len()), id),
            None => (self.buffer.len().min(self.next_size), crate::new_batch_id()),
        };
        let batch: Vec<LogRecord> = self.buffer.drain(..count).collect();

        match self.client.send_named(batch.clone(), &id).await {
            Ok(accepted) => {
                self.attempts = 0;
                self.next_size = self.batch_size;
                self.stats
                    .sent
                    .fetch_add(accepted.accepted as u64, Ordering::Relaxed);
                let rejected = accepted.rejected.len() as u64;
                if let Some(first) = accepted.rejected.first() {
                    self.stats.dropped.fetch_add(rejected, Ordering::Relaxed);
                    tracing::warn!(target: "owlogs_client", rejected, first = ?first, "owlogs rejected some rows");
                }
                self.replay_spool();
                true
            }
            // Too big for the server: send it again in halves.
            Err(SendError::Refused { status, .. })
                if status == PAYLOAD_TOO_LARGE && batch.len() > 1 =>
            {
                self.next_size = batch.len() / 2;
                self.requeue(batch);
                true
            }
            Err(SendError::Refused {
                status,
                error,
                pause,
            }) => {
                self.attempts = 0;
                match pause {
                    Pause::None => self.drop_batch(batch.len(), status, &error),
                    Pause::Long(delay) => {
                        self.drop_batch(batch.len(), status, &error);
                        self.pause(delay);
                    }
                    Pause::RetryAfter(delay) => {
                        self.unsent = Some((batch.len(), id));
                        self.requeue(batch);
                        self.pause(delay);
                    }
                }
                matches!(pause, Pause::None)
            }
            Err(error) => {
                self.attempts += 1;
                if self.attempts >= self.config.max_attempts {
                    self.attempts = 0;
                    self.spool_or_drop(batch, 0, &error.to_string());
                    return true;
                }
                tracing::debug!(target: "owlogs_client", %error, attempt = self.attempts, "owlogs send failed");
                self.unsent = Some((batch.len(), id));
                self.requeue(batch);
                let backoff = Duration::from_secs(1u64 << self.attempts.min(6)).min(MAX_BACKOFF);
                self.pause(backoff);
                false
            }
        }
    }

    fn requeue(&mut self, batch: Vec<LogRecord>) {
        for record in batch.into_iter().rev() {
            self.buffer.push_front(record);
        }
        while self.buffer.len() > self.config.max_buffer {
            self.unsent = None;
            self.buffer.pop_front();
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn drop_batch(&self, count: usize, status: u16, error: &str) {
        self.stats
            .dropped
            .fetch_add(count as u64, Ordering::Relaxed);
        tracing::warn!(target: "owlogs_client", count, status, error, "owlogs dropped a batch");
    }

    /// Keeps the rows in the spool when there is one, else drops them.
    fn spool_or_drop(&self, batch: Vec<LogRecord>, status: u16, error: &str) {
        if batch.is_empty() {
            return;
        }
        let count = batch.len();
        match &self.spool {
            Some(spool) => match spool.append(&batch) {
                Ok(left_out) => {
                    if left_out > 0 {
                        self.drop_batch(left_out, status, &format!("{error}; spool full"));
                    }
                    let count = count - left_out;
                    tracing::debug!(target: "owlogs_client", count, error, "owlogs kept a batch in the spool");
                }
                Err(spool_error) => {
                    self.drop_batch(count, status, &format!("{error}; spool: {spool_error}"));
                }
            },
            None => self.drop_batch(count, status, error),
        }
    }

    /// Moves spooled rows back into the buffer, as many as it has room for.
    fn replay_spool(&mut self) {
        let Some(spool) = &self.spool else {
            return;
        };
        let room = self.config.max_buffer.saturating_sub(self.buffer.len());
        match spool.take(room) {
            Ok(rows) if !rows.is_empty() => {
                tracing::debug!(target: "owlogs_client", count = rows.len(), "owlogs replays spooled rows");
                self.buffer.extend(rows);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(target: "owlogs_client", %error, "owlogs could not read its spool");
            }
        }
    }

    fn pause(&mut self, delay: Duration) {
        self.paused_until = Instant::now().checked_add(delay.min(MAX_PAUSE));
    }
}
