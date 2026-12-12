//! The hosted graph runtime: the [`Context`] every request handler shares, the session thread
//! and its job queue ([`spawn_session`], [`Runner`]), the change feed, the client of each
//! request, and the scheduled-jobs ticker ([`start_job_ticker`]).
//!
//! Threads: one session thread (64 MiB stack, [`SESSION_STACK_BYTES`]) owns the [`Session`] and
//! runs the jobs one after the other; every HTTP request gets a thread of its own (the host's)
//! that sends a job and waits for its answer ([`Context::call`]). A host may queue the jobs
//! elsewhere instead ([`Runner::Queue`], the CLI's reader pool of the read-only serving mode).
//!
//! Extension points of this module (each with the core default a host gets without it):
//! - **executor policy** ([`Runner`], [`JobQueue`]; default: one session thread, unbounded
//!   queue): how the jobs reach a session. The CLI's reader pool of `--server --read-only` is a
//!   [`JobQueue`] (bounded queue, per-client fairness, 503 when busy, its first worker takes
//!   over the session thread: [`spawn_session`]'s `takeover`);
//! - **request filter** ([`RequestFilter`]; default: none beyond the context's [`HostCheck`],
//!   which always runs first): sees each request the checks accepted before routing, refuses it,
//!   attaches an identity or marks it read-only ([`Request::mark_read_only`]);
//! - **extra routes** ([`Hooks::route`]; default: `404 unknown endpoint`): the `/api/`
//!   endpoints the core does not know (the CLI's AI Chat), plus the host's fields of
//!   `GET /api/info` and the statistics ([`Hooks`]);
//! - **run observer + cancel handle**: [`crate::RunObserver`] on the run registry
//!   ([`crate::Runs::with_observer`], [`ContextBuilder::runs`]).
//!
//! The graph resolver and the lifecycle (probes, loading, stopping, activity) are one level up,
//! in [`crate::Server`].
//!
//! Change feed: every job that changes the commit position of the served graph (or swaps the
//! graph: a view, a rollback) is recorded with the client that sent it (`X-Graphersal-Client`
//! of a browser tab, `mcp` for the MCP endpoint, `ai` for the AI Chat); `GET /api/v1/changes`
//! answers it without the session thread, so a tab polls it cheaply and reloads when somebody
//! else changed the graph.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use graphersal::auth::AccessPolicy;
use graphersal::exec::CancelToken;
use graphersal::persist::Store;
use graphersal_session::queries::SavedQuerySelection;
use graphersal_session::{Session, SessionPresets};
use serde_json::{Value, json};

use crate::host_check::HostCheck;
use crate::http::{HttpError, Request, Response};
use crate::runs::{self, Runs};
use crate::ui::Ui;
use crate::{job_workers, mcp};
use graphersal_session::problem::{Problem, ProblemCode, codes};

/// A job for the session: runs on the session thread (or a worker of a [`JobQueue`]) with the
/// session it owns.
pub type Job = Box<dyn FnOnce(&mut Session) + Send>;

/// Stack of the session thread: the scripting engine recurses on deeply nested values.
pub const SESSION_STACK_BYTES: usize = 64 * 1024 * 1024;

/// A failure of the runtime: a thread that cannot start, a graph that cannot be loaded.
///
/// `#[non_exhaustive]`: further failures may be added.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ServeError {
    /// The session could not be set up: the host's own error of [`spawn_session`]'s `setup`,
    /// shown as it is and kept as the [`std::error::Error::source`].
    Setup(Arc<dyn std::error::Error + Send + Sync>),
    /// A thread could not be started or ended early.
    Thread(String),
    /// The UI directory is not usable (the diagnostic, shown as it is).
    Ui(String),
    /// A lifecycle step out of order ([`crate::Server::ready`] twice).
    Lifecycle(String),
    /// A session job of the runtime could not run or answer (the session thread is gone, the
    /// job panicked), or the session refused the work ([`start_job_ticker`]'s time zone). An
    /// HTTP answer is a `500`.
    Session(String),
    /// The context has no MCP endpoint (`Context::mcp_connection` without
    /// `ContextBuilder::mcp` or `ContextBuilder::shared_mcp`, feature `mcp`).
    NoMcp(String),
    /// The host's [`JobQueue`] refused the job ([`Context::call`]). An HTTP answer is a `503`
    /// with `Retry-After: 1`.
    Busy(Busy),
    /// The session method of [`Context::call_fallible`] failed with this diagnostic. An HTTP
    /// answer is a `422`.
    Failed(String),
    /// A database could not be opened ([`crate::open_store`], [`crate::open_layer_store`],
    /// [`crate::layer_base_of_store`]): why, the diagnostic and the engine's error behind it.
    /// An HTTP answer is a `500`.
    Open(crate::open::OpenError),
    /// The context does not offer what was asked ([`Context::set_read_only`] on a context
    /// built without [`ContextBuilder::runtime_read_only`]). An HTTP answer is a `500`.
    Unsupported(String),
    /// The session method of [`Context::call_fallible`] failed with an error of a known class:
    /// its problem (code, detail, help). An HTTP answer is that problem with its code's status.
    Problem(Box<Problem>),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(source) => fmt::Display::fmt(source, f),
            Self::Busy(busy) => f.write_str(busy.message()),
            Self::Open(err) => fmt::Display::fmt(err, f),
            Self::Problem(problem) => f.write_str(problem.detail()),
            Self::Thread(message)
            | Self::Ui(message)
            | Self::Lifecycle(message)
            | Self::Session(message)
            | Self::NoMcp(message)
            | Self::Unsupported(message)
            | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Setup(source) => Some(source.as_ref()),
            Self::Open(err) => Some(err),
            Self::Thread(_)
            | Self::Ui(_)
            | Self::Lifecycle(_)
            | Self::Session(_)
            | Self::NoMcp(_)
            | Self::Unsupported(_)
            | Self::Busy(_)
            | Self::Problem(_)
            | Self::Failed(_) => None,
        }
    }
}

/// The HTTP answer of a runtime failure (the playground API's answers of [`Context::call`] and
/// [`Context::call_fallible`]): [`ServeError::Problem`] its problem, [`ServeError::Busy`] code
/// `6006` `busy` (`503` with `Retry-After: 1`), [`ServeError::Failed`] the generic `3000`
/// `operation_failed` (`422`), [`ServeError::Open`] the code of the engine error behind it (else
/// `4000`), every other failure `0001` `internal_error` (`500`); the detail is the error's
/// text.
impl From<ServeError> for HttpError {
    fn from(err: ServeError) -> Self {
        let code = match &err {
            ServeError::Problem(problem) => return HttpError::from((**problem).clone()),
            ServeError::Busy(_) => codes::BUSY,
            ServeError::Failed(text) => return HttpError::from(Problem::from(text.as_str())),
            ServeError::Open(open) => open
                .persist_error()
                .map(|err| ProblemCode::of_engine(err.code()))
                .unwrap_or(codes::PERSISTENCE_FAILED),
            ServeError::Setup(_)
            | ServeError::Thread(_)
            | ServeError::Ui(_)
            | ServeError::Lifecycle(_)
            | ServeError::Session(_)
            | ServeError::NoMcp(_)
            | ServeError::Unsupported(_) => codes::INTERNAL_ERROR,
        };
        HttpError::coded(code, err.to_string())
    }
}

/// A session error with its class (`graphersal_session::problem`).
impl From<graphersal_session::error::SessionError> for HttpError {
    fn from(err: graphersal_session::error::SessionError) -> Self {
        HttpError::from(Problem::from(err))
    }
}

/// Why a [`JobQueue`] did not take a job. Every one is a `503` with `Retry-After: 1`.
///
/// `#[non_exhaustive]`: a queue may refuse for further reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BusyReason {
    /// The queue is full.
    QueueFull,
    /// The job waited longer than the queue timeout.
    QueueTimeout,
    /// The client had too many jobs running or waiting.
    ClientLimit,
    /// The server is stopping.
    Stopping,
}

/// A job a [`JobQueue`] refused: the message of the `503` answer and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Busy {
    message: String,
    reason: BusyReason,
}

impl Busy {
    /// A refusal for `reason` answered with `message`.
    pub fn new(reason: BusyReason, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason,
        }
    }

    /// The message of the `503` answer.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Why the job was refused.
    pub fn reason(&self) -> BusyReason {
        self.reason
    }
}

/// **Extension point "executor policy"**: a queue of the host that runs the session jobs
/// instead of the one session thread (default: [`Runner::Session`], one session thread with an
/// unbounded queue). The CLI's reader pool of the read-only serving mode (`--server
/// --read-only`: N workers with a session each over the same graph, a bounded queue, a limit
/// per client) is one.
///
/// A context on a host queue offers no scheduled jobs (they need the one session that owns the
/// Store: `POST /api/v1/jobs/*` answers `409` [`JobQueue::scheduled_jobs_refusal`]) and adds
/// `serving` ([`JobQueue::status`]) to `GET /api/info`. A refusal ([`Busy`]) is a `503` with
/// `Retry-After: 1`. To let the queue's first worker use the session thread the graph was
/// loaded on, pass its loop as [`spawn_session`]'s `takeover`.
pub trait JobQueue: Send + Sync {
    /// Queues `job` for the client `key` (`page:<tab>`, `mcp:<session>`, `ai:<conversation>`,
    /// prefixed by `<byte length>:<identity>/` when the request carried an identity);
    /// `Err` when refused. The job's answer comes through the job itself.
    fn submit(&self, key: &str, job: Job) -> Result<(), Busy>;

    /// The `serving` value of `GET /api/info`: the queue's settings and load.
    fn status(&self) -> Value;

    /// The message of the `409` to `POST /api/v1/jobs/define|drop|enable|schedule|run` on this
    /// queue. Default: [`SCHEDULED_JOBS_REFUSAL`].
    fn scheduled_jobs_refusal(&self) -> String {
        SCHEDULED_JOBS_REFUSAL.to_string()
    }
}

/// The default answer of a host queue to a scheduled-jobs write
/// ([`JobQueue::scheduled_jobs_refusal`]).
pub const SCHEDULED_JOBS_REFUSAL: &str = "not available on this server: scheduled jobs need the \
    one session thread that owns the Store, and this server runs its jobs on a queue of its host";

/// Where the session jobs run: the **executor policy** of a [`Context`] (default:
/// [`Runner::Session`]).
///
/// `#[non_exhaustive]`: further ways of running jobs may be added.
#[non_exhaustive]
pub enum Runner {
    /// The read-write server: one session thread runs them one after the other (the job queue
    /// of [`spawn_session`]).
    Session(Sender<Job>),
    /// The read-only serving mode: a queue of the host ([`JobQueue`]).
    Queue(Arc<dyn JobQueue>),
}

/// **Extension point "extra routes"** and the host's additions to the core's answers (the CLI's
/// AI Chat and the embedding models it lists). Default: nothing added, an unknown `/api/`
/// endpoint answers `404 unknown endpoint /api/<endpoint>`. Every method has a default that
/// adds nothing.
///
/// Only `/api/` endpoints the core does not answer reach [`Hooks::route`] (after the request
/// filter, with the request's client set); a path outside `/api/` is a static file of the UI.
pub trait Hooks: Send + Sync {
    /// Adds the host's fields to `GET /api/info` (the core's fields are set already).
    fn add_info(&self, context: &Context, info: &mut Value) {
        let _ = (context, info);
    }

    /// Adds the host's part of the process to the session's statistics (`GET
    /// /api/v1/statistics`, the MCP `statistics` tool and resource).
    fn add_process_statistics(&self, context: &Context, statistics: &mut Value) {
        let _ = (context, statistics);
    }

    /// Answers an `/api/` endpoint the core does not know (`endpoint` without the `/api/`,
    /// `/api/v1/` or `/api/ui/` prefix: an endpoint the core does not classify reaches the host
    /// under each of them; `ai/...` only under `/api/ui/` and the deprecated `/api/`; `client`
    /// the request's client name), or `None`: `404 unknown endpoint`.
    fn route(
        &self,
        context: &Arc<Context>,
        request: &mut Request<'_>,
        endpoint: &str,
        query: &str,
        client: &str,
    ) -> Option<Result<Response, HttpError>> {
        let _ = (context, request, endpoint, query, client);
        None
    }
}

/// The hooks of a host that adds nothing.
struct NoHooks;

impl Hooks for NoHooks {}

/// **Extension point "request filter"**: sees each request of the API before routing (after
/// the lifecycle answers of [`crate::Server`]: probes, loading, stopping), refuses it or
/// attaches an identity ([`Request::set_identity`]; the extra routes read it from the request,
/// a [`crate::RunObserver`] from [`crate::RunInfo::identity`]), or marks it read-only
/// ([`Request::mark_read_only`]: the per-request access level; what a marked request may do is
/// the core's, who gets the mark is the host's). Default: none, only the context's
/// [`HostCheck`] (the loopback/`Host`/`Origin` checks).
///
/// The checks ALWAYS run first and a filter cannot replace or skip them (user decision
/// 2026-11-09): it only sees the requests they accepted. A host that relays requests from
/// another process forwards the original `Host` (and `Origin`) header, or builds the context's
/// [`HostCheck`] with the rules of the address the browser uses.
pub trait RequestFilter: Send + Sync {
    /// `Ok` to serve `request`, or the answer that refuses it (`{"error": message}` with the
    /// error's status).
    fn filter(&self, request: &mut Request<'_>) -> Result<(), HttpError>;
}

/// How many recent changes the feed keeps (a poller that missed more reloads anyway).
const FEED_RECENT: usize = 32;

/// The change feed: a version that grows with every change of the served graph, the commit
/// position after it, and who made the recent ones.
#[derive(Default)]
pub(crate) struct Feed {
    version: u64,
    pub(crate) commit_seq: u64,
    /// The last [`FEED_RECENT`] changes, oldest first.
    recent: VecDeque<FeedEntry>,
}

/// One change of the feed.
struct FeedEntry {
    version: u64,
    client: Client,
    commit_seq: u64,
}

/// Who sent a session job, for the change feed: the client (`X-Graphersal-Client` of a browser
/// tab, `mcp`, `ai`) and an optional detail (the AI Chat's conversation id).
#[derive(Clone, Default)]
pub(crate) struct Client {
    pub(crate) name: String,
    pub(crate) detail: Option<String>,
    /// Which client of the name, for the pool's fairness and cancellation: an MCP session id.
    key: Option<String>,
    /// The identity the request filter attached to the request ([`Request::identity`]).
    pub(crate) identity: Option<String>,
    /// The request is marked read-only ([`Request::mark_read_only`]); reset with every request
    /// like the identity.
    pub(crate) read_only: bool,
    /// The request is marked to hide the versions ([`Request::mark_hide_versions`]).
    pub(crate) hide_versions: bool,
    /// The number of a request without `X-Graphersal-Client`: its runs are keyed by it, so no
    /// other request can cancel them by id ([`Client::run_key`]).
    pub(crate) anonymous: Option<u64>,
    /// The host's disconnect signal of the request ([`Request::with_disconnect`]); the runs the
    /// request starts attach their tokens to it.
    pub(crate) disconnect: Option<crate::Disconnect>,
}

impl Client {
    /// A client with a detail.
    pub(crate) fn with_detail(name: &str, detail: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            detail: detail.map(str::to_string),
            key: None,
            identity: None,
            read_only: false,
            hide_versions: false,
            anonymous: None,
            disconnect: None,
        }
    }

    /// The same client told apart from others of its name by `key` (an MCP session id).
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) fn with_key(mut self, key: Option<&str>) -> Self {
        self.key = key.map(str::to_string);
        self
    }

    /// The key the pool counts and the run registry cancels this client's jobs by: `mcp` (+ its MCP session
    /// id), `ai` + the conversation id, or `page` + a browser page's `X-Graphersal-Client`.
    ///
    /// With an identity (the host's request filter, [`Request::set_identity`]) the key starts
    /// with it, as `<byte length>:<identity>/` (`5:alice/page:tab`): the client id is chosen by
    /// the client, so two principals sending the same `X-Graphersal-Client` get two keys and
    /// one cannot cancel the other's runs (SEC M3). The length prefix keeps the key unambiguous
    /// whatever the identity contains, and a key without an identity starts with a letter.
    /// Without an identity the key is the plain one (the CLI's dev server).
    pub(crate) fn pool_key(&self) -> String {
        self.prefixed(self.base_key())
    }

    /// The key the run registry files this client's runs under: [`Self::pool_key`], except a
    /// request without `X-Graphersal-Client`, whose key is unique (`anon:<n>`): the job queue
    /// still counts all such requests as one client (the pool's cap), but no request can
    /// cancel another's run by id.
    pub(crate) fn run_key(&self) -> String {
        match self.anonymous {
            Some(n) if self.name.is_empty() => self.prefixed(format!("anon:{n}")),
            _ => self.pool_key(),
        }
    }

    fn base_key(&self) -> String {
        match (self.name.as_str(), &self.key, &self.detail) {
            ("mcp", Some(key), _) => format!("mcp:{key}"),
            ("mcp", None, _) => "mcp".to_string(),
            ("ai", _, detail) => format!("ai:{}", detail.as_deref().unwrap_or_default()),
            (name, _, _) => format!("page:{name}"),
        }
    }

    fn prefixed(&self, base: String) -> String {
        match &self.identity {
            Some(identity) => format!("{}:{identity}/{base}", identity.len()),
            None => base,
        }
    }
}

/// The `by` of a change feed entry made under another identity than the one of the request
/// that reads the feed (`GET /api/v1/changes`): never that principal's client id. It cannot be a
/// client id (`X-Graphersal-Client` keeps letters, digits, `-` and `_` only), so no page takes
/// such a change for its own.
pub(crate) const FEED_OTHER_IDENTITY: &str = "another identity";

impl Feed {
    fn record(&mut self, client: Client, commit_seq: u64) {
        self.version += 1;
        self.commit_seq = commit_seq;
        if self.recent.len() == FEED_RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(FeedEntry {
            version: self.version,
            client,
            commit_seq,
        });
    }

    /// The feed as `viewer` (the identity of the request that reads it) may see it: a change
    /// made under another identity (anonymous counts as one) names neither its client nor its
    /// detail, `by` is [`FEED_OTHER_IDENTITY`]. Without identities every change is shown as
    /// it is.
    pub(crate) fn to_value(&self, viewer: Option<&str>) -> Value {
        json!({
            "version": self.version,
            "commit_seq": self.commit_seq,
            "recent": self.recent.iter().map(|entry| {
                if entry.client.identity.as_deref() != viewer {
                    return json!({
                        "version": entry.version, "by": FEED_OTHER_IDENTITY,
                        "commit_seq": entry.commit_seq,
                    });
                }
                let mut change = json!({
                    "version": entry.version,
                    "by": (!entry.client.name.is_empty()).then_some(&entry.client.name),
                    "commit_seq": entry.commit_seq,
                });
                if let Some(detail) = &entry.client.detail {
                    change["detail"] = json!(detail);
                }
                change
            }).collect::<Vec<_>>(),
        })
    }
}

thread_local! {
    /// The client of the request this thread answers (every request has a thread of its own):
    /// the `X-Graphersal-Client` id of a browser tab, `mcp`, or empty; `ai` (with the
    /// conversation id as detail) on an AI Chat turn's thread.
    pub(crate) static CLIENT: RefCell<Client> = RefCell::new(Client::default());
}

/// Whether the request this thread answers is marked read-only ([`Request::mark_read_only`]);
/// `false` on a thread that answers no request (a stream connection, the session thread).
pub(crate) fn request_read_only() -> bool {
    CLIENT.with(|c| c.borrow().read_only)
}

/// Whether the request this thread answers is marked to hide the versions
/// ([`Request::mark_hide_versions`]).
pub(crate) fn request_hide_versions() -> bool {
    CLIENT.with(|c| c.borrow().hide_versions)
}

/// Runs `run` with `client` as this thread's client (restored afterwards).
pub(crate) fn as_client<T>(client: Client, run: impl FnOnce() -> T) -> T {
    let previous = CLIENT.with(|c| c.replace(client));
    struct Restore(Option<Client>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                let _ = CLIENT.try_with(|c| *c.borrow_mut() = previous);
            }
        }
    }
    let _restore = Restore(Some(previous));
    run()
}

/// The commit position of the graph the session serves, and which graph it is (a view or a
/// rollback swaps it). Fails when the graph cannot be read.
pub(crate) fn position(session: &Session) -> Result<(usize, u64), graphersal::error::GraphError> {
    let graph = session.graph();
    Ok((
        Arc::as_ptr(graph) as *const () as usize,
        graph.last_commit_seq()?,
    ))
}

/// Starts the session thread: a [`Session`] with `presets` on a thread of
/// [`SESSION_STACK_BYTES`], set up by `setup` (load the graph; its answer is returned here once
/// it is done; its error, any `std::error::Error + Send + Sync` or a `String` diagnostic, comes
/// back as [`ServeError::Setup`]). Then the thread runs the jobs of the returned queue one after the other, or,
/// with `takeover` (the first worker of the host's [`JobQueue`]), hands the session to it.
///
/// Work outside a request (loading at start) is technical in the workload statistics;
/// [`Context::call`] sets each request's channel. A job that panics is a bug: the session (its
/// graph rolled back by the unit) serves on.
pub fn spawn_session<T, E>(
    presets: SessionPresets,
    setup: impl FnOnce(&mut Session) -> Result<T, E> + Send + 'static,
    takeover: Option<Job>,
) -> Result<(Sender<Job>, T), ServeError>
where
    T: Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + Send + 'static,
{
    let (jobs, queue) = channel::<Job>();
    let (ready, started) = channel::<Result<T, E>>();
    std::thread::Builder::new()
        .name("graphersal-session".to_string())
        .stack_size(SESSION_STACK_BYTES)
        .spawn(move || {
            graphersal::workload::set_thread_default(
                graphersal::workload::Channel::Playground,
                true,
            );
            let mut session = Session::with_presets(presets);
            let started = setup(&mut session);
            let failed = started.is_err();
            let _ = ready.send(started);
            if failed {
                return;
            }
            match takeover {
                Some(takeover) => takeover(&mut session),
                None => serve_jobs(&mut session, queue),
            }
        })
        .map_err(|err| {
            ServeError::Thread(format!("Error: cannot start the session thread: {err}"))
        })?;
    let started = started.recv().map_err(|_| {
        ServeError::Thread("Error: the session thread stopped while loading the graph".to_string())
    })?;
    started
        .map(|t| (jobs, t))
        .map_err(|err| ServeError::Setup(Arc::from(err.into())))
}

/// Runs the jobs of `queue` on `session` until every sender is gone.
fn serve_jobs(session: &mut Session, queue: Receiver<Job>) {
    for job in queue {
        // A panic is a bug; the session (its graph rolled back by the unit) serves on.
        if std::panic::catch_unwind(AssertUnwindSafe(|| job(session))).is_err() {
            tracing::error!(
                target: "graphersal::server",
                "a request panicked in the session (a bug, please report)"
            );
        }
    }
}

/// The states of [`Context::layered`].
pub(crate) struct Layered;

impl Layered {
    /// No job has run yet.
    pub(crate) const UNKNOWN: u8 = 0;
    /// A graph without layers (or one whose capabilities cannot be read).
    pub(crate) const PLAIN: u8 = 1;
    /// A layer over a frozen base (`StorageCapabilities::layered`).
    pub(crate) const LAYER: u8 = 2;

    /// The state of the graph `session` serves.
    fn of(session: &Session) -> u8 {
        match session.graph().capabilities() {
            Ok(capabilities) if capabilities.layered => Self::LAYER,
            _ => Self::PLAIN,
        }
    }
}

/// Where a [`Context`]'s jobs go (the [`Runner`], the session sender behind a lock).
enum Jobs {
    Session(Mutex<Sender<Job>>),
    Queue(Arc<dyn JobQueue>),
}

/// What every request handler shares: the job queue, the run registry, the served graph's
/// facts (its file, its Store, read-only), the UI, the change feed, the header checks and the
/// MCP endpoint. Built with [`Context::builder`].
pub struct Context {
    jobs: Jobs,
    /// The runs a client may cancel, each with a token of its own ([`runs`]).
    pub(crate) runs: Arc<Runs>,
    /// The playground UI: a directory over the embedded copy.
    pub(crate) ui: Ui,
    /// The `--graph` file, when the graph came from one ("Save to file" writes it back).
    pub(crate) source: Option<PathBuf>,
    /// The `--schema` file the graph was loaded with, when one was given.
    pub(crate) schema_source: Option<PathBuf>,
    /// Why "Save to file" saves nothing when the graph has no [`Self::source`] (the host's own
    /// words, such as "a layer store keeps every commit"); `None`: the default answer.
    pub(crate) save_refusal: Option<String>,
    /// The `Host`/`Origin` checks every request passes first.
    pub(crate) check: HostCheck,
    /// The host's request filter, run after the checks; `None`: none.
    pub(crate) filter: Option<Arc<dyn RequestFilter>>,
    /// Whether the host process counts its allocations (`GET /api/info` `memory_tracked`).
    pub(crate) memory_tracked: bool,
    /// The playground UI profile `GET /api/info` names (`ui_profile`), or `None`: the field is
    /// absent and the UI shows its built-in `full` profile.
    pub(crate) ui_profile: Option<Value>,
    /// The host's name, `GET /api/info` `server` ([`ContextBuilder::server_name`]); `None`:
    /// [`crate::DEFAULT_SERVER_NAME`].
    pub(crate) server_name: Option<String>,
    /// The host's own version, `GET /api/info` `server.version`
    /// ([`ContextBuilder::server_version`]); `None`: [`crate::VERSION`].
    pub(crate) server_version: Option<String>,
    /// Versions left out of `GET /api/info` ([`ContextBuilder::hide_versions`]).
    pub(crate) hide_versions: bool,
    /// Whether the host is a development server (`GET /api/info` `dev`,
    /// [`ContextBuilder::dev`]).
    pub(crate) dev: bool,
    /// The URL prefix a multi-graph host serves this context under (`/db/acme`, no trailing
    /// `/`; [`ContextBuilder::mount_path`]), or `None`: the server's root.
    pub(crate) mount_path: Option<String>,
    /// The session presets: their JSON (`GET /api/info`) and, once the host changed them
    /// ([`Context::set_presets`]), the presets every job brings its session to first.
    pub(crate) presets: Arc<crate::presets::Presets>,
    /// `--read-only` (or a Store opened read-only): the graph refuses every write and
    /// "Save to file" is refused. With [`Self::read_only_toggle`] the toggle's flag, which
    /// [`Context::set_read_only`] flips.
    pub(crate) read_only: Arc<AtomicBool>,
    /// The runtime read-only toggle ([`ContextBuilder::runtime_read_only`]); `None`: read-only
    /// is fixed for the context's life.
    pub(crate) read_only_toggle: Option<Arc<crate::read_only::Toggle>>,
    /// The Store of a `--graph <dir>`: checkpoints, marks, snapshot downloads, views, forks,
    /// rollbacks, the attic.
    pub(crate) store: Option<Arc<Store>>,
    /// The read-only view of a past state the session serves instead of the store's live
    /// graph (`POST /api/v1/store/view`), as `GET /api/info` reports it; `None`: the live graph.
    pub(crate) view: Mutex<Option<Value>>,
    /// The change feed (`GET /api/v1/changes`), updated by the session jobs.
    pub(crate) feed: Arc<Mutex<Feed>>,
    /// Whether the session serves a layered graph, as the last job saw it ([`Layered`]),
    /// refreshed by every job after which the session serves another graph.
    pub(crate) layered: Arc<AtomicU8>,
    /// The threads that do the work of the scheduled jobs ([`job_workers`]).
    pub(crate) job_workers: job_workers::JobWorkers,
    /// The MCP endpoint (`--mcp`), or `None`; possibly shared with the contexts of other
    /// graphs of the process (one endpoint: its statistics, sessions and token).
    pub(crate) mcp: Option<Arc<mcp::Mcp>>,
    /// The MCP profile of this context's requests and connections; `None`: the endpoint's
    /// default.
    #[cfg(feature = "mcp")]
    pub(crate) mcp_profile: Option<graphersal_mcp::Profile>,
    /// The route tag of the MCP sessions this context starts
    /// ([`ContextBuilder::mcp_session_route`]); `None`: unpinned sessions.
    #[cfg(feature = "mcp")]
    pub(crate) mcp_session_route: Option<String>,
    /// What the host adds.
    pub(crate) hooks: Arc<dyn Hooks>,
    /// The allow-list mode of the HTTP API ([`ContextBuilder::api_allow_list`]); `None`: every
    /// endpoint.
    pub(crate) allow_list: Option<Arc<AllowList>>,
    /// The run administration ([`ContextBuilder::admin_runs`]); `None`: off.
    pub(crate) admin_runs: Option<AdminRuns>,
    /// The file root ([`ContextBuilder::file_root`]); `None`: any path the process can write.
    pub(crate) file_root: Option<PathBuf>,
    /// The reader pool ([`ContextBuilder::readers`]); `None`: every job on the session thread.
    pub(crate) readers: Option<crate::readers::ReaderPool>,
}

/// The run administration of a context ([`ContextBuilder::admin_runs`]): its token, if any.
pub(crate) struct AdminRuns {
    pub(crate) token: Option<String>,
}

impl fmt::Debug for AdminRuns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the token itself.
        f.debug_struct("AdminRuns")
            .field("token", &self.token.as_ref().map(|_| "<set>"))
            .finish()
    }
}

/// The allow-list mode of a context's HTTP API: the saved queries `POST /api/v1/query` runs and
/// the access policy they run under.
#[derive(Debug)]
pub(crate) struct AllowList {
    pub(crate) selection: SavedQuerySelection,
    pub(crate) policy: AccessPolicy,
}

/// `path` as a mount path: one leading `/`, no trailing `/`; `None` for the root (`""`, `/`).
fn normalize_mount_path(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("/{trimmed}"))
    }
}

/// Builds a [`Context`].
pub struct ContextBuilder {
    runner: Runner,
    check: HostCheck,
    runs: Option<Arc<Runs>>,
    ui: Ui,
    source: Option<PathBuf>,
    schema_source: Option<PathBuf>,
    save_refusal: Option<String>,
    presets: Value,
    read_only: bool,
    runtime_read_only: Option<Option<String>>,
    store: Option<Arc<Store>>,
    commit_seq: u64,
    layered: u8,
    mcp: Option<Arc<mcp::Mcp>>,
    #[cfg(feature = "mcp")]
    mcp_profile: Option<graphersal_mcp::Profile>,
    #[cfg(feature = "mcp")]
    mcp_session_route: Option<String>,
    hooks: Option<Arc<dyn Hooks>>,
    filter: Option<Arc<dyn RequestFilter>>,
    memory_tracked: bool,
    ui_profile: Option<Value>,
    server_name: Option<String>,
    server_version: Option<String>,
    hide_versions: bool,
    dev: bool,
    mount_path: Option<String>,
    allow_list: Option<AllowList>,
    admin_runs: Option<AdminRuns>,
    file_root: Option<PathBuf>,
    readers: usize,
}

impl ContextBuilder {
    /// The run registry (shared with the host's graceful stop); default: a new one without an
    /// observer. A host that observes the runs passes [`Runs::with_observer`].
    pub fn runs(mut self, runs: Arc<Runs>) -> Self {
        self.runs = Some(runs);
        self
    }

    /// The UI ([`Ui::resolve`]); default: the embedded copy alone.
    pub fn ui(mut self, ui: Ui) -> Self {
        self.ui = ui;
        self
    }

    /// The file the graph came from ("Save to file" writes it back).
    pub fn source(mut self, source: Option<PathBuf>) -> Self {
        self.source = source;
        self
    }

    /// The schema file the graph was loaded with ("Save to file" writes the schema to it).
    pub fn schema_source(mut self, schema_source: Option<PathBuf>) -> Self {
        self.schema_source = schema_source;
        self
    }

    /// The answer (409) of "Save to file" (`POST /api/v1/save`) when the graph came from no file
    /// ([`Self::source`] `None`): why nothing is saved, in the host's words (a layer kept in
    /// memory, a layer store that keeps every commit). Default: "the graph did not come from a
    /// file".
    pub fn save_refusal(mut self, reason: Option<String>) -> Self {
        self.save_refusal = reason;
        self
    }

    /// The session presets as `GET /api/info` reports them (`SessionPresets::to_value`): the
    /// presets the session was launched with. [`Context::set_presets`] changes them later.
    pub fn presets(mut self, presets: Value) -> Self {
        self.presets = presets;
        self
    }

    /// The graph refuses every write; "Save to file" is refused. With
    /// [`Self::runtime_read_only`] the toggle's initial value; without it the host makes the
    /// graph refuse its writes itself (the CLI's `--read-only` registers a commit hook of its
    /// own), and the flag only answers `GET /api/info` `read_only` and refuses "Save to file".
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// The **runtime read-only toggle** (not covered by the compatibility policy): [`Context::set_read_only`] turns
    /// read-only on and off while the graph is served, without reopening it; `help` is the help
    /// text of its refusals (`None`: [`crate::READ_ONLY_HELP`]), shown after
    /// [`crate::READ_ONLY_HEADLINE`]. [`Self::read_only`] is its initial value. Default: off
    /// (read-only fixed for the context's life, as the CLI's dev server has it).
    ///
    /// While it is on, every unit that changes the graph (a query of the HTTP API or of an MCP
    /// tool, the element editor, schema, catalog, compression, index and advisor changes, a
    /// scheduled query) is vetoed at commit by a commit hook on the served graph, registered
    /// the first time read-only is turned on (on a Store its live graph) and never removed; the
    /// HTTP API refuses the writes that are no commit with `409` and the same text (store
    /// checkpoint, mark, rollback, attic restore and remove, compaction; `jobs/define`, `drop`,
    /// `enable`, `schedule`, `run`; save to file keeps its `409` "nothing is saved"); the job
    /// ticker starts no scheduled job (all of them pause, the workload statistics flush too).
    /// Reading, backups, forks, snapshots, views and verify stay allowed. `GET /api/info` and
    /// `GET /api/v1/changes` answer `read_only`, as does the MCP status of the context.
    ///
    /// The hook is on the graph, not on the context: two contexts over one session (or a graph
    /// a host serves in several contexts) refuse each other's writes while either one is
    /// read-only. Never ask for it on a graph whose writes are refused for good already (the
    /// CLI's `--read-only` hook): turning it off would not let writes through.
    pub fn runtime_read_only(mut self, help: Option<String>) -> Self {
        self.runtime_read_only = Some(help);
        self
    }

    /// The Store the session serves (`/api/v1/store*`).
    pub fn store(mut self, store: Option<Arc<Store>>) -> Self {
        self.store = store;
        self
    }

    /// The commit position of the loaded graph (the change feed starts there).
    pub fn commit_seq(mut self, commit_seq: u64) -> Self {
        self.commit_seq = commit_seq;
        self
    }

    /// Whether the loaded graph is a layer over a frozen base (`StorageCapabilities::layered`),
    /// as the host knows it from loading it: the MCP instructions then name the layer steps
    /// (`graphersal_mcp::Host::serves_layer`). Every job after which the session serves
    /// another graph refreshes it. Default: unknown until the first job, answered as a plain
    /// graph.
    pub fn layered(mut self, layered: bool) -> Self {
        self.layered = if layered {
            Layered::LAYER
        } else {
            Layered::PLAIN
        };
        self
    }

    /// The MCP endpoint (`POST /mcp`).
    #[cfg(feature = "mcp")]
    pub fn mcp(mut self, mcp: Option<graphersal_mcp::Mcp>) -> Self {
        self.mcp = mcp.map(Arc::new);
        self
    }

    /// The MCP endpoint (`POST /mcp`), shared with the contexts of the host's other graphs: one
    /// endpoint for the process (its statistics, MCP sessions, token and default profile),
    /// whose requests the graph resolver sends to this context, so this context's session runs
    /// their jobs ([`Context`] is the endpoint's `Host`).
    #[cfg(feature = "mcp")]
    pub fn shared_mcp(mut self, mcp: Arc<graphersal_mcp::Mcp>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// The MCP profile of this context's requests and connections (what an agent may do here:
    /// configuration, read-only flag, answer limit, access policy), chosen by the host;
    /// default: the endpoint's own ([`graphersal_mcp::Mcp::profile`]). Two contexts over the
    /// same session ([`Runner`]) with different profiles serve one graph to two kinds of
    /// clients, the resolver choosing which a request gets.
    #[cfg(feature = "mcp")]
    pub fn mcp_profile(mut self, profile: graphersal_mcp::Profile) -> Self {
        self.mcp_profile = Some(profile);
        self
    }

    /// The route tag that pins the MCP sessions this context starts to its graph
    /// (`graphersal_mcp::Host::session_route`): the versioned graph name the host's graph
    /// resolver resolved an alias to (`acme@2026.3`), or an opaque token. Every `initialize`
    /// this context answers mints an `Mcp-Session-Id` carrying it, and the resolver sends the
    /// session's later requests back here with `graphersal_mcp::session_route` (the request's
    /// [`crate::Request::header`] `Mcp-Session-Id`), also after its alias moved to another
    /// context. It must pass `graphersal_mcp::is_valid_session_route`, else `initialize` fails
    /// with a JSON-RPC error. Default: `None`, unpinned sessions (one graph needs none).
    #[cfg(feature = "mcp")]
    pub fn mcp_session_route(mut self, route: Option<String>) -> Self {
        self.mcp_session_route = route;
        self
    }

    /// What the host adds ([`Hooks`]: extra routes, `/api/info` and statistics fields);
    /// default: nothing.
    pub fn hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// The host's request filter ([`RequestFilter`]), run after the [`HostCheck`] of
    /// [`Context::builder`] (which always runs); default: none.
    pub fn filter(mut self, filter: Arc<dyn RequestFilter>) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Whether the host process counts its allocations (it installs
    /// `graphersal::alloc_tracking`'s allocator), as `GET /api/info` `memory_tracked` tells the
    /// UI; default: `false`.
    pub fn memory_tracked(mut self, tracked: bool) -> Self {
        self.memory_tracked = tracked;
        self
    }

    /// The playground UI profile this context's pages show, as `GET /api/info` `ui_profile`
    /// tells the UI: the name of a built-in profile (`"full"`, the playground as it always was;
    /// `"demo"`) or a profile object (`{name, title, startTab, can, tabs, cards, files}`, the
    /// format of the playground's `js/ui-profiles.js`); default: none, the field is absent and
    /// the UI shows `full`. The core passes the value through unchecked: the UI validates it
    /// and shows an unknown name or an invalid object as an error, never as another profile.
    /// The files a profile object's tabs load (`files` + `module`) are the host's to serve:
    /// [`Ui`] serves only the embedded playground and the UI directory (not covered by the compatibility policy).
    pub fn ui_profile(mut self, profile: Value) -> Self {
        self.ui_profile = Some(profile);
        self
    }

    /// The host's name, as `GET /api/info` `server.name` answers it (`"graphersal-server"`,
    /// ...); default: [`crate::DEFAULT_SERVER_NAME`], the CLI's dev server. It only names the
    /// host: the playground recognizes a Graphersal host by `api` ([`crate::API`]), never by
    /// this name (not covered by the compatibility policy).
    pub fn server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self
    }

    /// The host's own version, as `GET /api/info` `server.version` answers it; default:
    /// [`crate::VERSION`] (the dev server is the engine's own host). A host with its own
    /// release number (graphersal-server) sets it; `engine_version` stays this crate's
    /// (not covered by the compatibility policy).
    pub fn server_version(mut self, version: impl Into<String>) -> Self {
        self.server_version = Some(version.into());
        self
    }

    /// Leaves the versions out of `GET /api/info` (`server.version` and `engine_version`):
    /// nothing hides them unless the host says so (graphersal-server does for an anonymous
    /// caller when its `show_version_to_anonymous` is off). This is the static switch; a host
    /// that decides per request marks the request ([`crate::Request::mark_hide_versions`]).
    /// Default: `false` (not covered by the compatibility policy).
    pub fn hide_versions(mut self, hide: bool) -> Self {
        self.hide_versions = hide;
        self
    }

    /// Whether the host is a development server, as `GET /api/info` `dev` tells the UI (the
    /// playground shows its "DEV SERVER" badge then); default: `false`. The CLI's dev server
    /// sets it (not covered by the compatibility policy).
    pub fn dev(mut self, dev: bool) -> Self {
        self.dev = dev;
        self
    }

    /// The URL prefix a host serving several graphs mounts this context under (`/db/acme`),
    /// Not covered by the compatibility policy. The core does not route by it: the HOST strips the prefix from the request
    /// target when it builds the [`crate::Request`] (`/db/acme/api/info` -> `/api/info`, `/db/acme/`
    /// -> `/`) and picks the context in its [`crate::GraphResolver`]. The core only tells the
    /// clients where they are: `GET /api/info` answers it as `mount_path` (and `openapi` as
    /// `<mount>/openapi.json`), the MCP status (`/api/info` and `/api/v1/changes` `mcp.endpoint`)
    /// as `<mount>/mcp`. The playground's own URLs are relative, so its pages work under the
    /// prefix as long as the host redirects `/db/acme` to `/db/acme/`.
    ///
    /// The path is normalised to one leading `/` and no trailing `/` (`db/acme/` ->
    /// `/db/acme`); an empty path or `/` means the root (`None`). Default: `None`, the server's root
    /// (`mount_path` absent, `endpoint` `/mcp`: the answers of a host that sets none are
    /// unchanged).
    pub fn mount_path(mut self, path: Option<String>) -> Self {
        self.mount_path = path.and_then(|path| normalize_mount_path(&path));
        self
    }

    /// The **allow-list mode** of the HTTP API (not covered by the compatibility policy, like this crate): the context
    /// answers only `GET /api/info` (with `api_mode: "allow-list"`), `GET /api/v1/changes` and
    /// `POST /api/v1/query` `{name, params}` for the saved queries `selection` selects, each run
    /// under `policy` (the engine authorizes the run once, before it starts: a write the policy
    /// does not allow changes nothing and answers `{ok: false, error}`). Every other `/api/`
    /// endpoint (the host's extra routes included), `/mcp` and a saved query outside the
    /// selection (or one that does not exist) answer `403` with a plain message. Static files
    /// of the UI and `/openapi.json` stay served (they carry no data). The [`HostCheck`] and
    /// the request filter still run first. No parameter is bound by the server: the caller
    /// passes every parameter. Default: off (every endpoint; `POST /api/v1/query` runs any saved
    /// query under the playground's authorizer).
    ///
    /// A host builds the policy from the effects of the queries it selects, for example
    /// `AccessPolicy::read_only()` plus their `Create`/`Update`/`Delete` on `Data`
    /// (`graphersal::auth`).
    pub fn api_allow_list(mut self, selection: SavedQuerySelection, policy: AccessPolicy) -> Self {
        self.allow_list = Some(AllowList { selection, policy });
        self
    }

    /// The **run administration** (issue #32, not covered by the compatibility policy): `GET /api/v1/admin/runs` lists every
    /// queued or running run of this context's run registry ([`Runs::list`]) whatever its
    /// client (page, MCP session, AI Chat, a host's), with its id, client key, kind, state,
    /// start time, duration, the first [`crate::RUN_TEXT_HEAD_CHARS`] characters of its query
    /// text, identity and mount; `POST /api/v1/admin/runs/cancel` `{"id": n}` cancels one by its
    /// id ([`Runs::cancel_run`]), separate from a client's own `POST /api/v1/cancel`. Only the
    /// runs registered under this context's mount path ([`Self::mount_path`]) are listed and
    /// cancelled, so a host that shares one registry among several mounted graphs offers each
    /// graph's runs at its own mount; the host's own cross-graph view calls [`Runs::list`].
    ///
    /// `token`: when set, every admin request must carry it in the header
    /// `X-Graphersal-Admin-Token` (else `403`); `None` (or empty): no token, the request
    /// filter and the [`HostCheck`] are the only gates. `GET /api/info` then answers
    /// `admin_runs: {"token_required": bool}`. Default: off, the field is absent and both
    /// endpoints answer `404` (the query texts are other clients' data); the allow-list mode
    /// refuses them (`403`) like every other endpoint.
    pub fn admin_runs(mut self, token: Option<String>) -> Self {
        self.admin_runs = Some(AdminRuns {
            token: token.filter(|token| !token.is_empty()),
        });
        self
    }

    /// The **file root**: the directory every file path a client of this context names must
    /// lie in, so a client with write access cannot write files anywhere the process can.
    /// `None` (the default, the CLI dev server): any path, as before. With a root:
    ///
    /// - `POST /api/v1/jobs/define` runs under `AccessPolicy::allow_all().with_file_root(root)`
    ///   (`graphersal::auth`): a backup job's relative path is resolved under the root, a path
    ///   leaving it (absolute elsewhere, `..`, a symbolic link pointing out) is refused in the
    ///   answer's field errors, and the job stores the resolved path;
    /// - `POST /api/v1/catalog/load` refuses (`403`, nothing loaded) a catalog with a job that
    ///   writes outside the root, by [`crate::jobs_outside_file_root`];
    /// - the body's `dir` of `POST /api/v1/store/fork`, `store/attic/fork` and `store/backup` is
    ///   resolved under the root the same way (a relative `dir` is relative to the root, not to
    ///   the store's parent); outside it the answer is `403` "paths must lie inside the server's
    ///   file root". Without a `dir` the default directory next to the store is kept, wherever
    ///   the store lies.
    ///
    /// The root must exist when a path is checked (else `500` for a `dir`, a refusal for a
    /// job). Jobs already stored in a store the host loads are not checked here: the host
    /// checks them with [`crate::jobs_outside_file_root`].
    pub fn file_root(mut self, root: Option<PathBuf>) -> Self {
        self.file_root = root;
        self
    }

    /// **Readers in parallel**: up to `readers` threads (at most [`crate::MAX_READERS`]), each
    /// with a session of its own over the session's graph, run the client calls that only read
    /// beside the one session thread: `POST /api/v1/gql` (a query whose plan writes nothing) and
    /// `POST /api/v1/query` of a saved query written in GQL that reads only (dialect
    /// `graphersal-gql/1`), with their deprecated aliases. Default `0`: off, every job on the
    /// session thread (the CLI's dev server). Ignored with [`Runner::Queue`] (every job goes to
    /// the host's queue already).
    ///
    /// Whether a call reads is decided before anything runs: a GQL text naming a writing
    /// clause (`INSERT`, `SET`, `REMOVE`, `DELETE`, `DETACH`, `MERGE`, `CREATE`, `DROP`) or a
    /// `CALL` goes to the session thread at once; any other call goes to a reader, which runs it
    /// only when its plan (or the saved query's dialect) reads, and else hands it back unrun to
    /// the session thread. Writes, scheduled jobs, `POST /api/v1/execute`, `POST
    /// /api/v1/gremlin`, saved queries written in Rhai (their statements run as one unit), the
    /// playground's and MCP's jobs all stay on the session thread.
    ///
    /// A reader never sees a commit before it is complete, its commit hooks (a Store's journal
    /// sync) included: the writer holds the graph's lock exclusively until then. A call answered
    /// after a write's answer sees that write; calls in flight at the same time are not ordered
    /// (a read sent while an earlier write still waits may answer first). The readers start
    /// lazily (one more when every running reader is busy) and end with the context. Each reader
    /// keeps its own caches of prepared queries.
    pub fn readers(mut self, readers: usize) -> Self {
        self.readers = readers.min(crate::readers::MAX_READERS);
        self
    }

    /// The context.
    pub fn build(self) -> Arc<Context> {
        let read_only = Arc::new(AtomicBool::new(self.read_only));
        let readers = match (&self.runner, self.readers) {
            (Runner::Session(_), n) if n > 0 => {
                Some(crate::readers::ReaderPool(crate::readers::Readers::new(n)))
            }
            _ => None,
        };
        Arc::new(Context {
            jobs: match self.runner {
                Runner::Session(jobs) => Jobs::Session(Mutex::new(jobs)),
                Runner::Queue(queue) => Jobs::Queue(queue),
            },
            runs: self.runs.unwrap_or_default(),
            ui: self.ui,
            source: self.source,
            schema_source: self.schema_source,
            save_refusal: self.save_refusal,
            check: self.check,
            filter: self.filter,
            memory_tracked: self.memory_tracked,
            ui_profile: self.ui_profile,
            server_name: self.server_name,
            server_version: self.server_version,
            hide_versions: self.hide_versions,
            dev: self.dev,
            mount_path: self.mount_path,
            presets: Arc::new(crate::presets::Presets::new(self.presets)),
            read_only: read_only.clone(),
            read_only_toggle: self
                .runtime_read_only
                .map(|help| Arc::new(crate::read_only::Toggle::new(read_only, help))),
            store: self.store,
            view: Mutex::new(None),
            feed: Arc::new(Mutex::new(Feed {
                commit_seq: self.commit_seq,
                ..Feed::default()
            })),
            layered: Arc::new(AtomicU8::new(self.layered)),
            job_workers: job_workers::JobWorkers::default(),
            mcp: self.mcp,
            #[cfg(feature = "mcp")]
            mcp_profile: self.mcp_profile,
            #[cfg(feature = "mcp")]
            mcp_session_route: self.mcp_session_route,
            hooks: self.hooks.unwrap_or_else(|| Arc::new(NoHooks)),
            allow_list: self.allow_list.map(Arc::new),
            admin_runs: self.admin_runs,
            file_root: self.file_root,
            readers,
        })
    }
}

impl Context {
    /// A builder of the context whose jobs go to `runner` (the executor policy) and whose
    /// requests pass `check` (always, before any request filter).
    pub fn builder(runner: Runner, check: HostCheck) -> ContextBuilder {
        ContextBuilder {
            runner,
            check,
            runs: None,
            ui: Ui::embedded(),
            source: None,
            schema_source: None,
            save_refusal: None,
            presets: Value::Null,
            read_only: false,
            runtime_read_only: None,
            store: None,
            commit_seq: 0,
            layered: Layered::UNKNOWN,
            mcp: None,
            #[cfg(feature = "mcp")]
            mcp_profile: None,
            #[cfg(feature = "mcp")]
            mcp_session_route: None,
            hooks: None,
            filter: None,
            memory_tracked: false,
            ui_profile: None,
            server_name: None,
            server_version: None,
            hide_versions: false,
            dev: false,
            mount_path: None,
            allow_list: None,
            admin_runs: None,
            file_root: None,
            readers: 0,
        }
    }

    /// The file root ([`ContextBuilder::file_root`]), or `None`: any path.
    pub fn file_root(&self) -> Option<&Path> {
        self.file_root.as_deref()
    }

    /// The reader count ([`ContextBuilder::readers`]): `0` when off (also with a host queue).
    pub fn readers(&self) -> usize {
        self.readers.as_ref().map_or(0, |pool| pool.0.max())
    }

    /// How many reader threads run now (they start lazily; [`ContextBuilder::readers`]).
    /// `Result` for shared state (root rule 15; it does not fail today).
    pub fn readers_started(&self) -> Result<usize, ServeError> {
        Ok(self.readers.as_ref().map_or(0, |pool| pool.0.started()))
    }

    /// Whether the run administration is on ([`ContextBuilder::admin_runs`]).
    pub fn admin_runs_enabled(&self) -> bool {
        self.admin_runs.is_some()
    }

    /// The URL prefix the host mounts this context under ([`ContextBuilder::mount_path`],
    /// normalised: `/db/acme`), or `None`: the server's root.
    pub fn mount_path(&self) -> Option<&str> {
        self.mount_path.as_deref()
    }

    /// Whether the graph is served read-only now: the builder's [`ContextBuilder::read_only`],
    /// or what [`Context::set_read_only`] set last (`GET /api/info` `read_only`).
    pub fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::SeqCst)
    }

    /// Turns the runtime read-only toggle on or off ([`ContextBuilder::runtime_read_only`]),
    /// without reopening the graph: connections and MCP sessions stay. The flip is a session
    /// job, so every job queued before it (an HTTP request, an MCP tool call, a write) runs to
    /// its end first, under the old setting; every job after it sees the new one. The first
    /// turn on registers the commit hook on the served graph.
    ///
    /// A scheduled-job run already on a job worker thread when read-only turns on is not
    /// awaited: a write it commits after the flip is vetoed like any other (it ends as a failed
    /// run). A host that wants it finished first waits for [`Context::background_runs`] `0`
    /// before the call. With a host's [`JobQueue`] the flip runs on one of its workers: jobs
    /// running on the others at that moment are not awaited either.
    ///
    /// `Err`: [`ServeError::Unsupported`] on a context built without the toggle,
    /// [`ServeError::Problem`] when the graph refuses the hook (a storage without commit hooks;
    /// read-only stays as it was), the errors of [`Context::call`].
    pub fn set_read_only(&self, read_only: bool) -> Result<(), ServeError> {
        let Some(toggle) = &self.read_only_toggle else {
            return Err(ServeError::Unsupported(
                "the context has no runtime read-only toggle: build it with \
                 ContextBuilder::runtime_read_only"
                    .to_string(),
            ));
        };
        let toggle = toggle.clone();
        self.call_fallible(move |session| -> Result<(), String> {
            if read_only {
                toggle.ensure_registered(session)?;
            }
            toggle.on.store(read_only, Ordering::SeqCst);
            Ok(())
        })
    }

    /// Changes the session presets (the query limits, their ceilings, the Rhai limits and the
    /// script budget, as [`launch`](crate::launch) and [`ContextBuilder::presets`] took them) of
    /// the served graph at run time, without reloading it (not covered by the compatibility policy): every run that starts
    /// after the call (a query of the HTTP API, an MCP tool call, a scheduled query handed out)
    /// runs under `presets`, on the session thread and on every worker of a host's
    /// [`JobQueue`]; a run already running, or a scheduled run already handed out, keeps the
    /// presets it started with. `GET /api/info` `presets` and the statistics answer the new
    /// ones. The call does not wait for a running job: each session applies the change before
    /// its next job. Connections, MCP sessions, the graph and the Store stay as they are.
    ///
    /// `Err`: reserved (`Result` for shared state, root rule 15; it does not fail today).
    pub fn set_presets(&self, presets: SessionPresets) -> Result<(), ServeError> {
        self.presets.set(presets);
        Ok(())
    }

    /// The session presets every run starts under now, as `GET /api/info` reports them
    /// (`SessionPresets::to_value`): the builder's value until [`Self::set_presets`] changed
    /// them. `Err`: reserved (root rule 15; it does not fail today).
    pub fn presets(&self) -> Result<Value, ServeError> {
        Ok(self.presets.value())
    }

    /// The `409` of a write that is no commit while the runtime read-only toggle is on
    /// ([`ContextBuilder::runtime_read_only`]); `Ok` without the toggle or while it is off.
    pub(crate) fn refuse_runtime_writes(&self) -> Result<(), HttpError> {
        if self.runtime_read_only_on() {
            return Err(self.read_only_refusal());
        }
        Ok(())
    }

    /// The `403` (code `2010` `read_only_request`) of a write on a request the host marked
    /// read-only ([`Request::mark_read_only`]): the request's access, not the database's mode.
    pub(crate) fn request_read_only_refusal() -> HttpError {
        HttpError::coded(
            codes::READ_ONLY_REQUEST,
            format!(
                "{}. {}",
                crate::read_only::READ_ONLY_HEADLINE,
                crate::read_only::READ_ONLY_REQUEST_HELP
            ),
        )
    }

    /// The `409` (code `7003` `read_only`) of the runtime read-only toggle: its headline and
    /// help text.
    pub(crate) fn read_only_refusal(&self) -> HttpError {
        let text = match &self.read_only_toggle {
            Some(toggle) => toggle.refusal(),
            None => crate::read_only::READ_ONLY_HEADLINE.to_string(),
        };
        HttpError::coded(codes::READ_ONLY, text)
    }

    /// Whether the runtime read-only toggle is on (the job ticker pauses, the MCP status says
    /// read-only); `false` without the toggle.
    pub(crate) fn runtime_read_only_on(&self) -> bool {
        self.read_only_toggle.as_ref().is_some_and(|t| t.is_on())
    }

    /// The read-only flag the authorizer of a saved query in allow-list mode follows: the
    /// builder's fixed flag; with the toggle `false` (its commit hook refuses the writes, with
    /// its one message).
    pub(crate) fn fixed_read_only(&self) -> bool {
        self.read_only_toggle.is_none() && self.is_read_only()
    }

    /// Whether the HTTP API is in allow-list mode ([`ContextBuilder::api_allow_list`]).
    pub fn is_allow_list(&self) -> bool {
        self.allow_list.is_some()
    }

    /// The MCP endpoint, if the server has one.
    #[cfg(feature = "mcp")]
    pub fn mcp(&self) -> Option<&graphersal_mcp::Mcp> {
        self.mcp.as_deref()
    }

    /// The MCP profile of this context's requests and connections: its own
    /// ([`ContextBuilder::mcp_profile`]), else the endpoint's default; `None` without an
    /// endpoint.
    #[cfg(feature = "mcp")]
    pub fn mcp_profile(&self) -> Option<&graphersal_mcp::Profile> {
        let mcp = self.mcp.as_deref()?;
        Some(self.mcp_profile.as_ref().unwrap_or_else(|| mcp.profile()))
    }

    /// A new MCP connection (one MCP session over a stream: `graphersal_mcp::serve_lines`)
    /// whose jobs run on this context's session, under this context's profile;
    /// [`ServeError::NoMcp`] without an endpoint. The host picks the context (its graph and
    /// profile) from its own handshake, as the graph resolver does for a request.
    #[cfg(feature = "mcp")]
    pub fn mcp_connection(self: &Arc<Self>) -> Result<graphersal_mcp::Connection, ServeError> {
        let mcp = self.mcp.clone().ok_or_else(|| {
            ServeError::NoMcp(
                "the context has no MCP endpoint: build it with ContextBuilder::mcp or \
                 ContextBuilder::shared_mcp"
                    .to_string(),
            )
        })?;
        let profile = self.mcp_profile.clone();
        let host: Arc<dyn graphersal_mcp::Host> = self.clone();
        let connection = graphersal_mcp::Connection::new(mcp, host);
        Ok(match profile {
            Some(profile) => connection.with_profile(profile),
            None => connection,
        })
    }

    /// The Store the session serves, if any.
    pub fn store(&self) -> Option<&Arc<Store>> {
        self.store.as_ref()
    }

    /// The run registry.
    pub fn runs(&self) -> &Arc<Runs> {
        &self.runs
    }

    /// Gives a job's finished run back to the session. A commit made on the job's thread is in
    /// no session job's before and after, so it is recorded in the change feed here, when the
    /// position moved since `before` and the feed does not know the new one yet.
    pub(crate) fn finish_job_run(
        &self,
        before: Option<(usize, u64)>,
        finished: graphersal::jobs::JobFinished,
    ) {
        let feed = self.feed.clone();
        let client = CLIENT.with(|c| c.borrow().clone());
        let _ = self.call(move |session| {
            session.finish_job_run(finished);
            if let (Some(before), Ok(after)) = (before, position(session))
                && before.0 == after.0
                && before.1 != after.1
                && let Ok(mut feed) = feed.lock()
                && feed.commit_seq != after.1
            {
                feed.record(client, after.1);
            }
        });
    }

    /// Registers a run of this request's client stopped by `cancel` (the client's own id of
    /// it: `alias`; what it does: `kind` and its query `text`, for the run observer) until the
    /// answer is dropped; register it BEFORE its job is queued. A registry failure is a `500`.
    pub(crate) fn register_run(
        &self,
        alias: Option<&str>,
        cancel: CancelToken,
        kind: runs::RunKind,
        text: Option<&str>,
    ) -> Result<runs::Registered<'_>, HttpError> {
        let (key, identity, disconnect) = CLIENT.with(|c| {
            let client = c.borrow();
            (
                client.run_key(),
                client.identity.clone(),
                client.disconnect.clone(),
            )
        });
        // Before the job is queued: a client already gone cancels the run at once.
        if let Some(disconnect) = &disconnect {
            disconnect.attach(&cancel);
        }
        self.runs
            .register_with(
                &key,
                alias,
                cancel,
                runs::RunDetails {
                    kind: Some(kind),
                    text: text.map(str::to_string),
                    identity,
                    mount: self.mount_path.clone(),
                    unique_alias: true,
                },
            )
            .map_err(HttpError::from)
    }

    /// Runs `job` on the session thread and waits for its answer. A job that changes the
    /// served graph's commit position (or swaps the graph) is recorded in the change feed with
    /// the client of this request.
    ///
    /// `Err`: [`ServeError::Busy`] when the host's [`JobQueue`] refused the job,
    /// [`ServeError::Session`] when the session is not running or the job did not answer (it
    /// panicked). An HTTP host answers it through `From<ServeError> for HttpError` (`?`).
    pub fn call<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Session) -> T + Send + 'static,
    ) -> Result<T, ServeError> {
        let (reply, answer) = channel();
        let feed = self.feed.clone();
        let layered = self.layered.clone();
        let client = CLIENT.with(|c| c.borrow().clone());
        // The workload statistics count only the queries a client runs (`Session::execute*`)
        // under its channel; the page's drawing and panels are technical.
        let channel = match client.name.as_str() {
            "mcp" | "ai" => graphersal::workload::Channel::Mcp,
            _ => graphersal::workload::Channel::Playground,
        };
        let key = client.pool_key();
        let from_mcp = client.name == "mcp";
        // Built read-only with the runtime toggle: its commit hook goes on the graph before the
        // first job runs (the toggle registers it once).
        let toggle = self
            .read_only_toggle
            .clone()
            .filter(|toggle| toggle.is_on());
        // The runs this thread registered for this job: running from its start (the run
        // administration's state).
        let starting = runs::pending_runs();
        let presets = self.presets.clone();
        let readers = self.readers.as_ref().map(|pool| pool.0.clone());
        let job: Job = Box::new(move |session| {
            runs::mark_running(&starting);
            // The presets the host set since this session last ran a job (Context::set_presets):
            // in force from this job on; a job already running keeps its own.
            if let Err(err) = presets.ensure_applied(session) {
                let _ = reply.send(Err(ServeError::Session(err)));
                return;
            }
            if let Some(toggle) = toggle
                && let Err(err) = toggle.ensure_registered(session)
            {
                let _ = reply.send(Err(ServeError::Session(err)));
                return;
            }
            let before = position(session);
            let out = graphersal::workload::scope(channel, true, || job(session));
            let after = position(session);
            // Another graph (or the first job): whether it is a layer, for the MCP instructions.
            let swapped = match (&before, &after) {
                (Ok(before), Ok(after)) => before.0 != after.0,
                _ => true,
            };
            if swapped || layered.load(Ordering::Relaxed) == Layered::UNKNOWN {
                layered.store(Layered::of(session), Ordering::Relaxed);
            }
            // Another graph: the readers serve it from their next job on (published before
            // this job answers, so a later call of the client reads it).
            if swapped
                && let Some(readers) = &readers
                && readers.has_template()
                && let Err(err) = readers.publish(session)
            {
                tracing::warn!(target: "graphersal::server", "{err}");
            }
            // The change feed is a notification for the other clients: a position that cannot
            // be read before or after counts as a change (they reload and see for themselves).
            let changed = match (&before, &after) {
                (Ok(before), Ok(after)) => before != after,
                _ => true,
            };
            if changed && let Ok(mut feed) = feed.lock() {
                let seq = match (&after, &before) {
                    (Ok(after), _) | (Err(_), Ok(after)) => after.1,
                    (Err(_), Err(_)) => 0,
                };
                feed.record(client, seq);
            }
            let _ = reply.send(Ok(out));
        });
        match &self.jobs {
            Jobs::Session(jobs) => {
                let sent = match jobs.lock() {
                    Ok(jobs) => jobs.send(job).is_ok(),
                    Err(_) => false,
                };
                if !sent {
                    return Err(ServeError::Session(
                        "the session is not running".to_string(),
                    ));
                }
            }
            Jobs::Queue(queue) => {
                queue.submit(&key, job).map_err(|refused| {
                    // The MCP endpoint's usage statistics count its refusals by kind.
                    if from_mcp && let Some(mcp) = &self.mcp {
                        mcp::record_refusal(mcp, refused.reason());
                    }
                    ServeError::Busy(refused)
                })?;
            }
        }
        answer
            .recv()
            .map_err(|_| ServeError::Session("the request failed inside the session".to_string()))?
    }

    /// Whether reading calls go to the reader pool ([`ContextBuilder::readers`]).
    pub(crate) fn has_readers(&self) -> bool {
        self.readers.is_some()
    }

    /// Runs a call that may only read on a reader ([`ContextBuilder::readers`]) and waits for
    /// its answer: `read` on a reader's session answers `Some` when the call read (it ran
    /// there) or `None` when it may write (nothing ran); then `write` runs on the session
    /// thread ([`Self::call`]), as it does at once without readers. Never both.
    pub(crate) fn call_reading<T: Send + 'static>(
        &self,
        read: impl FnOnce(&mut Session) -> Option<T> + Send + 'static,
        write: impl FnOnce(&mut Session) -> T + Send + 'static,
    ) -> Result<T, ServeError> {
        let Some(pool) = self.readers.as_ref().map(|pool| pool.0.clone()) else {
            return self.call(write);
        };
        if !pool.has_template() {
            // The first reading call: the readers' template, taken on the session thread
            // (where every later one is published).
            let publisher = pool.clone();
            self.call(move |session| {
                if publisher.has_template() {
                    return Ok(());
                }
                publisher.publish(session)
            })?
            .map_err(ServeError::Session)?;
        }
        let (reply, answer) = channel::<Result<Option<T>, ServeError>>();
        let client = CLIENT.with(|c| c.borrow().clone());
        let channel_of = match client.name.as_str() {
            "mcp" | "ai" => graphersal::workload::Channel::Mcp,
            _ => graphersal::workload::Channel::Playground,
        };
        let starting = runs::pending_runs();
        let presets = self.presets.clone();
        let job: crate::readers::ReaderJob = Box::new(move |slot| {
            runs::mark_running(&starting);
            let out = match slot.session() {
                Err(err) => Err(ServeError::Session(err)),
                Ok(session) => match presets.ensure_applied(session) {
                    Err(err) => Err(ServeError::Session(err)),
                    Ok(()) => Ok(graphersal::workload::scope(channel_of, true, || {
                        read(session)
                    })),
                },
            };
            Box::new(move || {
                let _ = reply.send(out);
            })
        });
        if pool.submit(job).is_err() {
            // No reader can take it: the session thread runs the call.
            return self.call(write);
        }
        match answer.recv() {
            Ok(Ok(Some(out))) => Ok(out),
            Ok(Ok(None)) => self.call(write),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(ServeError::Session(
                "the request failed inside a reader session".to_string(),
            )),
        }
    }

    /// The host's job queue, if this is the read-only serving mode.
    pub(crate) fn queue(&self) -> Option<&Arc<dyn JobQueue>> {
        match &self.jobs {
            Jobs::Queue(queue) => Some(queue),
            Jobs::Session(_) => None,
        }
    }

    /// A session method that fails ([`Context::call`]): the failure is [`ServeError::Problem`],
    /// the error with its class (a `SessionError` or `StoreError` its code, a plain diagnostic
    /// text the generic `3000` `operation_failed`, a `422` answer), so the HTTP answer keeps the
    /// error's code and status.
    pub fn call_fallible<T: Send + 'static, E: Into<Problem> + Send + 'static>(
        &self,
        job: impl FnOnce(&mut Session) -> Result<T, E> + Send + 'static,
    ) -> Result<T, ServeError> {
        self.call(job)?
            .map_err(|err| ServeError::Problem(Box::new(err.into())))
    }

    /// How many scheduled-job runs this context handed to its job workers are running or
    /// waiting for their worker (the runs of [`start_job_ticker`] and of `POST /api/v1/jobs/run`),
    /// until each one's result is back in the session. Part of the **activity** extension point
    /// beside [`crate::Server::idle_for`] (which counts requests only): a host's idle logic
    /// that must not stop during background work waits for `0`, and a host that closes the
    /// Store stops the ticker ([`JobTicker::stop`]) first, then waits for `0`. `Result` for
    /// shared state (root rule 15; it does not fail today).
    pub fn background_runs(&self) -> Result<usize, ServeError> {
        Ok(self.job_workers.active())
    }

    /// The session's statistics with the host's part of the process added
    /// ([`Hooks::add_process_statistics`]). Served by `GET /api/v1/statistics` and the MCP
    /// `statistics` tool.
    pub(crate) fn with_process_memory(&self, mut statistics: Value) -> Value {
        self.hooks.add_process_statistics(self, &mut statistics);
        statistics
    }
}

/// How often the server ticks the scheduled jobs of the active store.
const JOB_TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// The handle of the ticker [`start_job_ticker`] started.
///
/// The ticker's thread holds its [`Context`] weakly: it ends by itself at its next tick once the
/// host dropped the last [`Context`] (or the session is gone), so it never keeps the session's
/// job queue, the session thread or the Store alive. [`JobTicker::stop`] stops it at once and
/// waits for its thread (at most the tick it is in, a short session job). Dropping the handle
/// lets the ticker run on, like a dropped [`std::thread::JoinHandle`] (the CLI's dev server
/// ticks until the process ends without keeping it).
///
/// The job worker threads also hold their context weakly. A host that closes the Store stops
/// the ticker first, waits until [`Context::background_runs`] is `0` (a run still on a worker
/// when its context is gone finishes without giving its result back), then drops its contexts
/// (the session's job queue closes and the session thread ends) or shuts the Store down.
#[derive(Debug)]
pub struct JobTicker {
    /// Told to stop (one message); dropped with the handle, which lets the ticker run on.
    stop: Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl JobTicker {
    /// Stops the ticker and waits for its thread (at most the tick it is in). `Err`
    /// ([`ServeError::Thread`]) when the thread ended by a panic (a bug).
    pub fn stop(self) -> Result<(), ServeError> {
        // An `Err`: the thread ended already (its context is gone).
        let _ = self.stop.send(());
        self.thread
            .join()
            .map_err(|_| ServeError::Thread("the scheduled-jobs thread panicked".to_string()))
    }
}

/// Ticks the session's scheduled jobs (book page "Scheduled Jobs") from a thread of its own,
/// in the time zone `zone` (the machine's; `None`: the session's default), until the returned
/// [`JobTicker`] is stopped or the context is gone (the last [`Context`] dropped, or the session
/// thread ended). Each tick is a short session job like a browser call
/// that only decides what is due; the work happens on job worker threads (one per job group).
/// While the runtime read-only toggle is on ([`ContextBuilder::runtime_read_only`]) a tick
/// sends no job: every scheduled job pauses until it is off again.
/// `Err` when the session does not take the time zone ([`ServeError::Session`]: an unknown
/// zone, or the session job could not run; then no ticker starts) or when the thread cannot
/// start.
pub fn start_job_ticker(
    context: &Arc<Context>,
    zone: Option<String>,
) -> Result<JobTicker, ServeError> {
    if let Some(zone) = zone {
        let named = zone.clone();
        context
            .call(move |session| session.set_time_zone(&zone))
            .map_err(|err| {
                ServeError::Session(format!(
                    "cannot set the time zone '{named}' of the scheduled jobs: {err}"
                ))
            })?
            .map_err(|err| {
                ServeError::Session(format!(
                    "cannot set the time zone '{named}' of the scheduled jobs: {err}"
                ))
            })?;
    }
    start_ticker(context, JOB_TICK)
}

/// The ticker of [`start_job_ticker`], ticking every `tick` (tests tick faster).
pub(crate) fn start_ticker(
    context: &Arc<Context>,
    tick: std::time::Duration,
) -> Result<JobTicker, ServeError> {
    let context = Arc::downgrade(context);
    let (stop, stopped) = channel::<()>();
    let thread = std::thread::Builder::new()
        .name("graphersal-jobs".to_string())
        .spawn(move || {
            let mut stopped = Some(stopped);
            loop {
                match stopped.as_ref().map(|stopped| stopped.recv_timeout(tick)) {
                    // Stopped by `JobTicker::stop`.
                    Some(Ok(())) => break,
                    Some(Err(std::sync::mpsc::RecvTimeoutError::Timeout)) => {}
                    // The handle is gone: tick on, until the context is gone.
                    Some(Err(std::sync::mpsc::RecvTimeoutError::Disconnected)) => {
                        stopped = None;
                        std::thread::sleep(tick);
                    }
                    None => std::thread::sleep(tick),
                }
                // Held for this tick only.
                let Some(context) = context.upgrade() else {
                    break;
                };
                // Read-only at run time: every scheduled job pauses.
                if context.runtime_read_only_on() {
                    continue;
                }
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_micros() as i64);
                let due = context.call(move |session| {
                    let before = position(session).ok();
                    session
                        .start_due_jobs(now)
                        .map(|runs| (before, runs))
                        .map_err(|err| tracing::warn!(%err, "cannot start the scheduled jobs"))
                });
                match due {
                    // The session thread is gone: the server is stopping.
                    Err(_) => break,
                    Ok(Err(())) => {}
                    Ok(Ok((before, runs))) => {
                        for run in runs {
                            job_workers::start(&context, before, run, None);
                        }
                    }
                }
            }
        })
        .map_err(|err| ServeError::Thread(err.to_string()))?;
    Ok(JobTicker { stop, thread })
}
