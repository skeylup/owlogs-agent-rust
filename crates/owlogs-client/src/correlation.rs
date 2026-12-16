//! Which workflow a span's rows belong to. A workflow is what one request or
//! command causes, jobs included: its rows share a `trace_id`, each execution
//! has its own `span_id` and points at its dispatcher with `parent_span_id`.
//!
//! With the `laravel` feature the trace and the dispatcher's span travel in
//! Laravel Rust's hidden context, which the queue hands to every job. Without
//! it, each request and job is a trace of its own.

use std::time::Instant;

use crate::measure::Measures;
use crate::new_batch_id;

/// Laravel's spans that are an execution of their own.
pub(crate) const EXECUTIONS: [&str; 4] = ["request", "job", "command", "scheduled_task"];
/// The columns hold 26 characters.
const ID_LENGTH: usize = 26;
const SPAN_LENGTH: usize = 16;
/// Commands that outlive what they run: a worker or a server is not a
/// workflow, and its context must not hand its trace to the jobs it runs.
const LONG_RUNNING: [&str; 5] = [
    "queue:work",
    "queue:listen",
    "schedule:work",
    "schedule:run",
    "serve",
];

/// An execution span's identifiers, kept in the span's extensions.
pub(crate) struct Execution {
    pub span: String,
    pub trace: Option<String>,
    pub parent: Option<String>,
    pub started: Instant,
    /// No other unit is around this one: its end closes the measures.
    pub outermost: bool,
    /// The outermost unit's list, which nested units record into.
    pub measures: Measures,
    /// Set once the dispatching context was read: it is not there when the
    /// span opens, only for the rows logged inside it.
    linked: bool,
}

pub(crate) fn is_long_running(command: &str) -> bool {
    LONG_RUNNING.contains(&command)
}

pub(crate) fn span_id() -> String {
    let mut id = new_batch_id();
    id.truncate(SPAN_LENGTH);
    id
}

/// An id (a request's, a job's) as a trace id.
pub(crate) fn trace_id(id: &str) -> String {
    id.chars().filter(|c| *c != '-').take(ID_LENGTH).collect()
}

impl Execution {
    /// `enclosing` is the list of the unit around this one, if any.
    pub(crate) fn new(enclosing: Option<Measures>) -> Self {
        Self {
            started: Instant::now(),
            outermost: enclosing.is_none(),
            measures: enclosing.unwrap_or_default(),
            span: span_id(),
            trace: None,
            parent: None,
            linked: false,
        }
    }

    /// Completes the identifiers from the context at hand. A `job` hangs
    /// under its dispatcher; a request, a command or a task starts the
    /// workflow. An outermost unit with no id of its own gets a random trace,
    /// by which its last row is found again.
    pub(crate) fn link(&mut self, name: &str, own_id: Option<&str>) {
        if self.linked {
            return;
        }
        let own_trace = own_id.map(trace_id);
        #[cfg(feature = "laravel")]
        if crate::laravel::link(self, name == "job", own_trace.as_deref()) {
            self.linked = true;
            return;
        }
        #[cfg(not(feature = "laravel"))]
        let _ = name;
        self.trace = own_trace
            .or_else(|| self.trace.take())
            .or_else(|| self.outermost.then(|| trace_id(&new_batch_id())));
    }
}
