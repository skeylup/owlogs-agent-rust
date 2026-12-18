//! Background sender: [`Reporter::report`] never blocks nor fails; a task
//! batches the rows, sends them, retries on network errors and honours the
//! server's pauses (`Retry-After`, quota).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use std::path::PathBuf;

use owlogs_protocol::{LogRecord, MAX_LOGS_PER_REQUEST, limits};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};

use crate::rules::{self, FetchTask, Rules};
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
    /// The application's own key patterns, hidden before a row is queued on top of the
    /// shared list (`owlogs_protocol::redaction`): a key holding one of them, separators
    /// and case aside, has its value replaced by `********`.
    pub redact_keys: Vec<String>,
    /// The shared list of secret, payment, identity and one-time-code keys. `false` keeps only
    /// [`Self::redact_keys`].
    pub redact_builtin: bool,
    /// Card numbers (Luhn), IBANs and JWTs are hidden in any other text value.
    pub redact_values: bool,
    /// Fetch the workspace's interception rules from the server and apply them to each batch
    /// before it is sent (see [`crate::rules`]).
    pub rules: bool,
    /// Where the rules are fetched from, when it is not the ingest URL with `/rules` for
    /// `/ingest`.
    pub rules_url: Option<String>,
    /// How often the rules are asked for again (at least [`rules::MIN_REFRESH`]).
    pub rules_refresh: Duration,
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
            redact_keys: Vec::new(),
            redact_builtin: true,
            redact_values: true,
            rules: true,
            rules_url: None,
            rules_refresh: Duration::from_secs(600),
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
    redaction: Arc<redact::Redaction>,
    /// The task not started yet ([`Reporter::start_on_thread`]).
    launch: Option<Launch>,
}

type Launch = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

impl Reporter {
    /// Starts the background task on the current Tokio runtime.
    pub fn start(client: Client, config: Config) -> Self {
        let (reporter, worker, receiver) = Self::prepare(client, config);
        tokio::spawn(worker.run(receiver));
        reporter
    }

    /// Like [`Self::start`], for a caller without a Tokio runtime yet (an application setting
    /// up its logger before its runtime starts): the first row starts the task, on a thread of
    /// its own. Nothing runs before it.
    pub fn start_on_thread(endpoint: String, api_key: String, config: Config) -> Self {
        let (commands, receiver, config, stats, redaction) = Self::channel(config);
        let sent = Arc::clone(&stats);
        let launch: Box<dyn FnOnce() + Send> = Box::new(move || {
            let spawned = std::thread::Builder::new()
                .name("owlogs-reporter".to_owned())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build();
                    // Without a runtime the receiver drops and every row is counted as dropped.
                    if let Ok(runtime) = runtime {
                        let client = Client::with_endpoint(endpoint, api_key);
                        runtime.block_on(Worker::new(client, config, sent).run(receiver));
                    }
                });
            // Same as above: a thread that cannot start drops the receiver.
            drop(spawned);
        });
        Self {
            commands,
            stats,
            redaction,
            launch: Some(Arc::new(Mutex::new(Some(launch)))),
        }
    }

    fn prepare(client: Client, config: Config) -> (Self, Worker, mpsc::Receiver<Command>) {
        let (commands, receiver, config, stats, redaction) = Self::channel(config);
        let worker = Worker::new(client, config, Arc::clone(&stats));
        let reporter = Self {
            commands,
            stats,
            redaction,
            launch: None,
        };
        (reporter, worker, receiver)
    }

    #[allow(clippy::type_complexity)]
    fn channel(
        mut config: Config,
    ) -> (
        mpsc::Sender<Command>,
        mpsc::Receiver<Command>,
        Config,
        Arc<Stats>,
        Arc<redact::Redaction>,
    ) {
        // Out of range settings must not panic the application.
        config.max_buffer = config.max_buffer.clamp(1, Semaphore::MAX_PERMITS);
        config.flush_interval = config
            .flush_interval
            .clamp(MIN_FLUSH_INTERVAL, MAX_FLUSH_INTERVAL);
        let (commands, receiver) = mpsc::channel(config.max_buffer);
        let redaction = Arc::new(redact::Redaction::new(
            config.redact_builtin,
            &config.redact_keys,
            config.redact_values,
        ));
        (commands, receiver, config, Arc::default(), redaction)
    }

    /// Starts the thread of [`Self::start_on_thread`], once.
    fn wake(&self) {
        let Some(launch) = &self.launch else {
            return;
        };
        let pending = launch.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(start) = pending {
            start();
        }
    }

    /// Starts a reporter configured like the PHP agent: `OWLOGS_API_KEY`,
    /// `OWLOGS_INGEST_URL` (full URL), optional `OWLOGS_ENABLED` and
    /// `OWLOGS_BATCH_SIZE`; `OWLOGS_REDACT_KEYS` (extra key patterns, comma separated),
    /// `OWLOGS_REDACT_BUILTIN=false` and `OWLOGS_REDACT_VALUES=false` tune the redaction;
    /// `OWLOGS_RULES=false` turns the server's interception rules off and `OWLOGS_RULES_URL`
    /// sets where they are fetched from.
    /// `None` when disabled or not configured.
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
        let off = |name: &str| {
            read(name).is_some_and(|value| matches!(value.trim(), "false" | "0" | "off" | "no"))
        };
        if let Some(keys) = read("OWLOGS_REDACT_KEYS") {
            config.redact_keys = keys
                .split(',')
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned)
                .collect();
        }
        config.redact_builtin = !off("OWLOGS_REDACT_BUILTIN");
        config.redact_values = !off("OWLOGS_REDACT_VALUES");
        config.rules = !off("OWLOGS_RULES");
        config.rules_url = read("OWLOGS_RULES_URL");
        Some(Self::start(client, config))
    }

    /// Queues a row. When the queue is full the row is dropped and counted.
    pub fn report(&self, mut record: LogRecord) {
        redact::redact(&mut record, &self.redaction);
        self.wake();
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
        redact::redact(&mut record, &self.redaction);
        self.wake();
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
        redact::redact(&mut row, &self.redaction);
        self.wake();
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
    /// The workspace's interception rules, applied to a batch as it is sent.
    rules: Arc<Rules>,
    /// The task that keeps them fresh; it stops with the worker.
    fetching: Option<FetchTask>,
}

impl Worker {
    fn new(client: Client, config: Config, stats: Arc<Stats>) -> Self {
        let batch_size = config.batch_size.clamp(1, MAX_LOGS_PER_REQUEST);
        Self {
            client,
            batch_size,
            next_size: batch_size,
            spool: config.spool_dir.as_deref().map(Spool::new),
            config,
            buffer: VecDeque::new(),
            paused_until: None,
            attempts: 0,
            stats,
            unsent: None,
            rules: Arc::default(),
            fetching: None,
        }
    }

    /// Starts fetching the rules, once, unless they are off or there is nowhere to fetch from.
    fn fetch_rules(&mut self) {
        if !self.config.rules || self.fetching.is_some() {
            return;
        }
        let Some(url) = rules::rules_url(&self.client.endpoint, self.config.rules_url.as_deref())
        else {
            return;
        };
        let task = rules::keep_fresh(
            self.client.clone(),
            url,
            Arc::clone(&self.rules),
            self.config.rules_refresh.max(rules::MIN_REFRESH),
        );
        self.fetching = Some(FetchTask(tokio::spawn(task)));
    }

    async fn run(mut self, mut receiver: mpsc::Receiver<Command>) {
        let mut ticker = tokio::time::interval(self.config.flush_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        self.replay_spool();
        self.fetch_rules();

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

        match self
            .client
            .send_named(self.rules.outgoing(&batch), &id)
            .await
        {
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

#[cfg(test)]
mod thread_tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::Duration;

    use owlogs_protocol::LogRecord;

    use super::{Config, Reporter};

    #[test]
    fn a_reporter_without_a_runtime_starts_with_its_first_row() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let url = format!(
            "http://{}/ingest",
            listener.local_addr().expect("an address")
        );
        let config = Config {
            flush_interval: Duration::from_millis(20),
            // The first request this test reads is the one that carries the row.
            rules: false,
            ..Config::default()
        };
        let reporter = Reporter::start_on_thread(url, "owl_test".to_owned(), config);

        reporter.report(LogRecord::default());

        let (mut request, _) = listener.accept().expect("the row is sent");
        let mut first = [0; 4];
        request.read_exact(&mut first).expect("a request");
        assert_eq!(&first, b"POST");
    }
}
