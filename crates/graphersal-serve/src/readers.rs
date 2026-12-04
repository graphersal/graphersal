//! The reader pool of a context ([`crate::ContextBuilder::readers`]): threads with a [`Session`]
//! each over the SAME graph as the one session thread ([`Session::template`]), which run the
//! client calls that only read ([`crate::Context`]'s `call_reading`) beside the session thread,
//! which keeps every write and every other job.
//!
//! - **What runs here**: only a call that reads, decided by the reader before anything runs
//!   (graphersal-session's `run_gql_text_reading` / `run_saved_query_text_reading`); a call that
//!   may write comes back unrun and goes to the session thread. Nothing is ever run twice.
//! - **What a reader sees**: each traversal takes the graph's read lock, which a writer's unit
//!   holds exclusively from its first write until its commit (and the commit's hooks, the
//!   journal's fsync included) is done: a reader never sees an uncommitted or not yet durable
//!   commit, and a call answered after a write's answer sees that write. The pool changes
//!   nothing in commits, journal syncs or locks.
//! - **Threads**: started lazily, one more each time a call finds every reader busy, up to the
//!   configured count; named `graphersal-reader-<n>`, with the session thread's stack. The
//!   queue is unbounded like the session thread's (the host's connection limit bounds it).
//! - **Graph swaps**: the session thread publishes a new template (a new generation) after a
//!   job that made it serve another graph (a view, a rollback, a layer), before that job
//!   answers; a reader rebuilds its session at the start of its next job, and an idle reader
//!   drops a session of an older generation when woken.
//! - **Lifetime**: the threads hold the pool, never the [`crate::Context`]; dropping the context
//!   closes the pool, and every reader ends after its current job (the graph, the Store's live
//!   graph, is released with them).

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use graphersal_session::{Session, SessionTemplate};

use crate::context::SESSION_STACK_BYTES;

/// A job for a reader: runs on a reader thread with its slot (the session, built from the
/// current template on demand) and answers how to deliver its answer, which the reader calls
/// once it counts itself free again (so the caller's next call finds it free).
pub(crate) type ReaderJob = Box<dyn FnOnce(&mut ReaderSlot) -> Deliver + Send>;

/// Delivers a reader job's answer to its caller.
pub(crate) type Deliver = Box<dyn FnOnce() + Send>;

/// The largest reader count a host may configure.
pub const MAX_READERS: usize = 64;

/// What one reader thread owns: its session and the template generation it was built from.
#[derive(Default)]
pub(crate) struct ReaderSlot {
    session: Option<(u64, Session)>,
    pool: Option<Arc<Readers>>,
}

impl ReaderSlot {
    /// The reader's session for the pool's current template, built (again) when the template
    /// changed since; `Err` when the pool has no template (not reached: a job is queued only
    /// after the template was taken) or the session cannot be built.
    pub(crate) fn session(&mut self) -> Result<&mut Session, String> {
        let Some(pool) = self.pool.clone() else {
            return Err("the reader has no pool".to_string());
        };
        let current = pool.generation.load(Ordering::Acquire);
        let stale = !matches!(&self.session, Some((generation, _)) if *generation == current);
        if stale {
            // Dropped first: the old session may hold a graph the session thread left.
            self.session = None;
            let (generation, template) = {
                let template = pool.template();
                match template.as_ref() {
                    Some((generation, template)) => (*generation, template.clone()),
                    None => return Err("the readers have no session template yet".to_string()),
                }
            };
            let session = template
                .session()
                .map_err(|err| format!("cannot start a reader session: {err}"))?;
            self.session = Some((generation, session));
        }
        match &mut self.session {
            Some((_, session)) => Ok(session),
            None => Err("the reader has no session".to_string()),
        }
    }
}

/// The queue and the threads' counts.
#[derive(Default)]
struct State {
    queue: VecDeque<ReaderJob>,
    /// Reader threads running (busy or waiting).
    started: usize,
    /// Reader threads running a job.
    busy: usize,
    /// Set when the context is dropped: the readers end.
    closed: bool,
}

/// The reader pool of one context.
pub(crate) struct Readers {
    max: usize,
    state: Mutex<State>,
    work: Condvar,
    /// The session template the readers build their sessions from, with its generation;
    /// `None` until the first reading call took it from the session thread.
    template: Mutex<Option<(u64, SessionTemplate)>>,
    /// The generation of [`Self::template`] (read without the lock at every job start).
    generation: AtomicU64,
}

impl Readers {
    /// A pool of at most `max` reader threads (none started yet).
    pub(crate) fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max: max.min(MAX_READERS),
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            template: Mutex::new(None),
            generation: AtomicU64::new(0),
        })
    }

    /// The configured reader count.
    pub(crate) fn max(&self) -> usize {
        self.max
    }

    /// How many reader threads are running.
    pub(crate) fn started(&self) -> usize {
        self.lock().started
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change is a few plain assignments: the state stays consistent after a panic.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn template(&self) -> MutexGuard<'_, Option<(u64, SessionTemplate)>> {
        self.template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the readers have a template (the first reading call takes it).
    pub(crate) fn has_template(&self) -> bool {
        self.template().is_some()
    }

    /// Takes `session`'s template as the readers' current one (a new generation). Runs on
    /// the session thread: at the first reading call, and after a job that made the session
    /// serve another graph (before that job answers), so a reader's next job serves it too.
    pub(crate) fn publish(&self, session: &Session) -> Result<(), String> {
        let template = session
            .template()
            .map_err(|err| format!("cannot share the session with the readers: {err}"))?;
        {
            let mut current = self.template();
            let generation = current.as_ref().map_or(0, |(generation, _)| *generation) + 1;
            *current = Some((generation, template));
            self.generation.store(generation, Ordering::Release);
        }
        // Idle readers drop a session of the older graph.
        self.work.notify_all();
        Ok(())
    }

    /// Queues `job` for a reader, starting one more reader when every running one is busy
    /// (up to the configured count). `Err(job)` when no reader can run it: the pool is closed,
    /// or no reader thread exists and none could be started; the caller runs the call on the
    /// session thread instead.
    pub(crate) fn submit(self: &Arc<Self>, job: ReaderJob) -> Result<(), ReaderJob> {
        let mut state = self.lock();
        if state.closed || self.max == 0 {
            return Err(job);
        }
        state.queue.push_back(job);
        let free = state.started.saturating_sub(state.busy);
        if free < state.queue.len() && state.started < self.max {
            let number = state.started;
            let pool = self.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("graphersal-reader-{number}"))
                .stack_size(SESSION_STACK_BYTES)
                .spawn(move || pool.serve());
            match spawned {
                Ok(_) => state.started += 1,
                Err(err) => {
                    tracing::warn!(
                        target: "graphersal::server",
                        "cannot start a reader thread: {err}"
                    );
                    if state.started == 0 {
                        // Nobody would ever take it.
                        return match state.queue.pop_back() {
                            Some(job) => Err(job),
                            None => Ok(()),
                        };
                    }
                }
            }
        }
        drop(state);
        self.work.notify_one();
        Ok(())
    }

    /// The loop of one reader thread: takes the queued jobs until the pool is closed.
    fn serve(self: Arc<Self>) {
        graphersal::workload::set_thread_default(graphersal::workload::Channel::Playground, true);
        let mut slot = ReaderSlot {
            session: None,
            pool: Some(self.clone()),
        };
        loop {
            let job = {
                let mut state = self.lock();
                loop {
                    if let Some(job) = state.queue.pop_front() {
                        state.busy += 1;
                        break job;
                    }
                    if state.closed {
                        state.started = state.started.saturating_sub(1);
                        return;
                    }
                    // A session of an older graph is not kept while waiting.
                    let current = self.generation.load(Ordering::Acquire);
                    if matches!(&slot.session, Some((generation, _)) if *generation != current) {
                        slot.session = None;
                    }
                    state = self
                        .work
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            // A panic is a bug; the reader serves on (a reader never holds a unit).
            let deliver = std::panic::catch_unwind(AssertUnwindSafe(|| job(&mut slot)));
            {
                let mut state = self.lock();
                state.busy = state.busy.saturating_sub(1);
            }
            match deliver {
                Ok(deliver) => deliver(),
                Err(_) => {
                    // Its session may be in any state: built again for the next job.
                    slot.session = None;
                    tracing::error!(
                        target: "graphersal::server",
                        "a request panicked in a reader session (a bug, please report)"
                    );
                }
            }
        }
    }

    /// Closes the pool: no new job, every reader ends after its current one; the queued jobs
    /// are dropped (their callers get no answer: not reached while a request holds the
    /// context).
    pub(crate) fn close(&self) {
        {
            let mut state = self.lock();
            state.closed = true;
            state.queue.clear();
        }
        self.work.notify_all();
        // The template holds the graph: released now, not with the last reader.
        *self.template() = None;
    }
}

/// The pool as a [`crate::Context`] owns it: closed when the context is dropped.
pub(crate) struct ReaderPool(pub(crate) Arc<Readers>);

impl Drop for ReaderPool {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The words of a GQL text that send it to the session thread at once (the request thread's
/// hint): the writing clauses and `CALL` (a saved query it calls may write). The reader decides
/// exactly anyway; a word inside a string literal only costs the reader's speed.
const GQL_WRITE_WORDS: [&str; 9] = [
    "INSERT", "SET", "REMOVE", "DELETE", "DETACH", "MERGE", "CREATE", "DROP", "CALL",
];

/// Whether the GQL text `query` names a writing clause or a `CALL` (ASCII case-insensitive,
/// whole words): such a call goes to the session thread without asking a reader.
pub(crate) fn gql_may_write(query: &str) -> bool {
    query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|word| {
            GQL_WRITE_WORDS
                .iter()
                .any(|write| word.eq_ignore_ascii_case(write))
        })
}

#[cfg(test)]
mod tests {
    use super::gql_may_write;

    #[test]
    fn the_hint_finds_the_writing_clauses_and_calls_as_whole_words() {
        for text in [
            "INSERT (:P {id: 1})",
            "MATCH (p) SET p.x = 1",
            "match (p) detach delete p",
            "MATCH (p) REMOVE p.x",
            "MERGE (p:P {id: 1})",
            "CALL kb.find() YIELD x RETURN x",
            "MATCH (p)\nset p.x = 1",
        ] {
            assert!(gql_may_write(text), "{text}");
        }
        for text in [
            "MATCH (p:Person {id: $id}) RETURN p.name",
            "MATCH (p:Person) WHERE p.settled RETURN p.inserted_at AS created",
            "MATCH (a)-[:KNOWS]->(b) RETURN count(DISTINCT b) AS c",
            "MATCH (p {name: 'x'}) RETURN p.callsign, p.dropped",
        ] {
            assert!(!gql_may_write(text), "{text}");
        }
    }
}
