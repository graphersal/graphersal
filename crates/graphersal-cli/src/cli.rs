//! Command-line front end for `graphersal`.
//!
//! Besides the interactive REPL, the binary runs as a one-shot query runner: a script arrives on
//! `stdin` or through `--eval`, the rendered result is written to `stdout`, the diagnostic of a
//! failing query to `stderr`, and nothing else is printed. That makes the output directly
//! assertable from a shell script, a CI job, or an AI agent verifying a Gremlin-like query.

use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use graphersal::schema::{GraphSchema, SchemaMode, VisualizeFormat};
use graphersal::script::ScriptLimits;
use graphersal::{
    ElementProperty, GraphSource,
    exec::{RenderOptions, Spelling},
    prelude::Graph,
    storage::{LayerBase, LayeredGraph},
};
use graphersal_session::storage::SessionGraph;
use rhai::{Dynamic, Engine, Scope};

/// What a script run by the CLI may do: everything ([`AllowAll`](graphersal::auth::AllowAll),
/// the library's default). The CLI is a trusted local front end: the user runs their own scripts
/// on their own graph and files.
pub fn authorizer() -> Arc<dyn graphersal::auth::Authorizer> {
    Arc::new(graphersal::auth::AllowAll)
}

/// The embedding models of the database the CLI serves (an opened Store's catalog, or the
/// models a `.gsnap` carries), with where they come from and the notes about them, for the
/// dev server's start banner. Filled by [`GraphSpec::open`] / [`GraphSpec::load`].
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(feature = "dev-server"), allow(dead_code))]
pub struct ServedModels {
    /// The models (catalog kind 5), each with its licence and state.
    pub models: Vec<graphersal::persist::ModelInfo>,
    /// Where they are kept: `stored in <store>` or `carried by <file>`.
    pub source: String,
    /// The notes about them (models stored but none the default, models the schema names that
    /// the database does not keep, ...).
    pub notes: Vec<String>,
}

/// The models [`served_models`] answers.
static SERVED: Mutex<Option<ServedModels>> = Mutex::new(None);

/// Set by the dev server: the model notes of an open are kept for its start banner instead of
/// being printed at once.
static DEFER_MODEL_NOTES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The embedding models of the database the CLI serves (empty: only the built-in
/// `hash-ngram/1`), with the notes about them.
#[cfg_attr(not(feature = "dev-server"), allow(dead_code))]
pub fn served_models() -> ServedModels {
    SERVED
        .lock()
        .ok()
        .and_then(|served| served.clone())
        .unwrap_or_default()
}

/// Keeps the model notes of the next open for the caller's own output (the dev server's start
/// banner) instead of printing them as `note:` lines.
#[cfg_attr(not(feature = "dev-server"), allow(dead_code))]
pub fn defer_model_notes() {
    DEFER_MODEL_NOTES.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Records the models of the opened database (`source`: `stored in <store>` / `carried by
/// <file>`) and prints one line per served model and the notes (unless deferred).
fn serve_models(models: Vec<graphersal::persist::ModelInfo>, source: String, notes: Vec<String>) {
    use graphersal::persist::ModelState;
    if !DEFER_MODEL_NOTES.load(std::sync::atomic::Ordering::Relaxed) {
        let place = source
            .strip_prefix("stored in ")
            .map(|store| format!("the store {store}"))
            .or_else(|| source.strip_prefix("carried by ").map(str::to_string))
            .unwrap_or_else(|| source.clone());
        for model in &models {
            let headline = match model.state {
                ModelState::Loaded => {
                    format!("loaded the embedding model {} from {place}", model.repo)
                }
                ModelState::NotLoaded => format!(
                    "the embedding model {} of {place} is served, loaded at its first use",
                    model.repo
                ),
                _ => continue,
            };
            let note = crate::out::Note::new(headline)
                .detail("full name", &model.identity)
                .detail("licence", license_text(&model.license));
            crate::out::print_note("note", &note.text());
        }
        for note in &notes {
            crate::out::print_note("note", note);
        }
    }
    if let Ok(mut served) = SERVED.lock() {
        *served = Some(ServedModels {
            models,
            source,
            notes,
        });
    }
}

/// The Q5.5 note of a database that holds models but none is the default (`None` otherwise).
pub fn no_default_note(models: &[graphersal::persist::ModelInfo], store: &str) -> Option<String> {
    (!models.is_empty() && !models.iter().any(|m| m.default)).then(|| {
        // The one model by its name; of several, the user picks.
        let repo = match models {
            [only] => only.repo.as_str(),
            _ => "<repo>",
        };
        crate::out::Note::new(format!(
            "the store {store} holds embedding models but none is the default"
        ))
        .detail("effect", "embed() without a model name uses hash-ngram/1")
        .detail("name one", format!("#{{embedder: \"{}\"}}", models[0].repo))
        .command(
            "or make one the default, so embed() without a model name uses it",
            format!("graphersal store models default {store} {repo}"),
        )
        .text()
    })
}

/// The notes about the models of the Store at `path` (holding `models` for a schema that names
/// `schema_models`): none the default, models the schema names that the store does not keep.
fn store_model_notes(path: &str, models: &[graphersal::persist::ModelInfo]) -> Vec<String> {
    let mut notes: Vec<String> = no_default_note(models, path).into_iter().collect();
    for model in models {
        match &model.state {
            graphersal::persist::ModelState::Damaged { reason }
            | graphersal::persist::ModelState::Unsupported { reason } => notes.push(
                crate::out::Note::new(format!(
                    "the embedding model {} of the store {path} is not served",
                    model.repo
                ))
                .detail("why", reason)
                .text(),
            ),
            graphersal::persist::ModelState::Missing => notes.push(
                crate::out::Note::new(format!(
                    "the embedding model {} of the store {path} is not served",
                    model.repo
                ))
                .detail("why", "its blob is missing")
                .command(
                    "download the model into the local models directory",
                    format!("graphersal embed-model download {}", model.repo),
                )
                .command(
                    "import it into the store in place of the missing copy",
                    format!(
                        "graphersal embed-model import {} --into {path} --replace",
                        model.repo
                    ),
                )
                .text(),
            ),
            _ => {}
        }
    }
    notes
}

/// An SPDX licence id as people write it (the Hub states ids in lower case: `mit`,
/// `apache-2.0`); an id it does not know stays as it is.
pub fn license_text(id: &str) -> String {
    match id.to_ascii_lowercase().as_str() {
        "mit" => "MIT".to_string(),
        "apache-2.0" => "Apache-2.0".to_string(),
        "bsd-2-clause" => "BSD-2-Clause".to_string(),
        "bsd-3-clause" => "BSD-3-Clause".to_string(),
        "cc-by-4.0" => "CC-BY-4.0".to_string(),
        "cc-by-sa-4.0" => "CC-BY-SA-4.0".to_string(),
        "cc-by-nc-4.0" => "CC-BY-NC-4.0".to_string(),
        "gpl-3.0" => "GPL-3.0".to_string(),
        "agpl-3.0" => "AGPL-3.0".to_string(),
        _ => id.to_string(),
    }
}

/// The usage error of a flag or args-file key 0.5.0 removed (`--embedder`,
/// `--default-embedder`): the models a database uses are imported into it.
pub fn removed_embedder_flag(flag: &str) -> String {
    crate::out::Note::new(format!(
        "{flag} was removed in 0.5.0: the models a database uses are imported into it; queries \
         name the model by its repository or use the database's default"
    ))
    .command(
        "import a model into the store",
        "graphersal embed-model import <repo> --into <store>",
    )
    .text()
}

/// The IANA name of the local time zone of this machine, for the scheduled jobs: the `TZ`
/// variable when it names one (optionally with a leading `:`), else the target of the
/// `/etc/localtime` link (`.../zoneinfo/Europe/Berlin`); `None` when neither tells (the jobs
/// then run in UTC).
#[cfg(feature = "dev-server")]
pub fn local_time_zone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let name = tz.trim_start_matches(':');
        if graphersal::jobs::Scheduler::new()
            .with_time_zone(name)
            .is_ok()
        {
            return Some(name.to_string());
        }
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let text = target.to_string_lossy();
    let name = text.split("zoneinfo/").nth(1)?;
    graphersal::jobs::Scheduler::new()
        .with_time_zone(name)
        .is_ok()
        .then(|| name.to_string())
}

/// Exit code returned when every script evaluated successfully.
pub const EXIT_OK: i32 = 0;
/// Exit code returned when a script failed to evaluate.
pub const EXIT_QUERY_ERROR: i32 = 1;
/// Exit code returned when the invocation itself is invalid: unknown flags or an unreadable graph.
pub const EXIT_USAGE_ERROR: i32 = 2;

/// Default number of top-level results a displayed result shows.
pub const DEFAULT_MAX_ROWS: usize = 100;
/// Default number of items a nested collection inside a displayed result shows.
pub const DEFAULT_MAX_ITEMS: usize = 100;

/// Usage text printed by `--help`.
pub const HELP: &str = r#"graphersal - Graphersal interactive REPL and one-shot Gremlin-like query runner

USAGE:
    graphersal [OPTIONS]                 # interactive REPL (/help lists its commands)
    graphersal [OPTIONS] <SCRIPT>        # evaluate SCRIPT, print the result, exit
    graphersal [OPTIONS] --in            # evaluate the script read from stdin, print the result, exit
    graphersal --graph <SOURCE> --server [--port N] [--host ADDR] [--ui-dir DIR] [--ui-profile P]
               [--mcp [--mcp-read-only] [--mcp-token SECRET] [--mcp-query-tools] [--mcp-instructions FILE]
               [--mcp-max-chars N] [--mcp-config FILE]]
               [--ai FILE] [--admin-runs [--admin-runs-token SECRET]]
               [--read-only [--workers N] [--queue N] [--queue-timeout S]
               [--max-inflight-per-client N] [--drain-timeout S]] [--max-connections N]
                                         # DEV server: the playground UI over HTTP (unstable),
                                         # optionally an MCP endpoint for AI agents
    graphersal store <COMMAND> <DIR> ... # manage a Store (graphersal store help)
    graphersal embed-model <COMMAND> ... # download and list embedding models
                                         # (graphersal embed-model help)
    graphersal health [--ready] [--host ADDR] [--port N]
                                         # probe a running --server: exit 0 when /healthz
                                         # (/readyz) answers 200 (graphersal health --help)
    graphersal mcp-cost [--graph SRC] [--mcp-config FILE] [--read-only] [--mcp-query-tools]
                                         # what the MCP prompt (instructions + tools) costs an
                                         # agent's context, without starting a server
                                         # (graphersal mcp-cost --help)

OPTIONS:
    -g, --graph <SOURCE>   Graph to run against: "modern" (TinkerPop Modern, the default),
                           "empty", "large" (generated 110k benchmark graph), "tree"
                           (filesystem-like sample tree for glob_path), or a path to a
                           GraphSON (*.json, *.jsonl, *.graphson) or GraphML (*.xml,
                           *.graphml) file, or a packed snapshot (*.gsnap, written by
                           g.export_snapshot(path)), or a Store (graphersal store create
                           <dir>): a directory, or a single-file store (*.gstore): opened
                           read-write, every commit is written to its write-ahead log before
                           it returns. Data a GraphSON import skips (dates, unsupported types)
                           is listed in a note on stderr.
        --schema <FILE>    Schema file (the schema format, JSON) for the --graph: with a
                           GraphSON or GraphML file it is set on the new empty graph first and
                           the file is imported against it as one unit, so declared logical
                           types (uuid, array, object) come back and open/closed modes are
                           enforced; with modern, empty, large or tree it is applied to that
                           graph (validated). Data that violates it fails the start (exit 1).
                           Refused with a Store or a .gsnap snapshot: they carry their schema.
                           With --server, "Save to file" writes the schema back to it too.
        --schema-mode <M>  With --schema: overrides the file's "mode": none, open or closed.
        --create-store     With --graph <dir>: create the store there when it does not exist
                           yet (the directory must be missing or empty; a path ending in
                           .gstore becomes a single-file store).
        --read-only        Serve the --graph read-only: every write (queries, schema, saved
                           queries, indexes, "Save to file") is refused. A Store is loaded
                           without its lock and nothing in it is written (no recovery cut, no
                           checkpoint, no workload statistics), so a read-only file system, a
                           :ro container mount or a file without write permission works; its
                           Store panel and history are not offered. A Store that cannot be
                           opened for writing (no permission, read-only file system) falls back
                           to this mode with a note. With --server it is the READ-ONLY SERVING
                           MODE: the playground pages and MCP clients run their queries in
                           parallel on a pool of workers (--workers, --queue, --queue-timeout,
                           --max-inflight-per-client, --max-connections, --drain-timeout),
                           under the SAFE script limits, --timeout 30000 and
                           --max-materialized-bytes 524288000 unless those flags say otherwise.
        --layer            Run on an empty layer over the --graph (not covered by the compatibility policy): the loaded
                           graph becomes the frozen base, every write goes to the layer in
                           memory and nothing is saved (a Store is opened read-only, without
                           its lock; "Save to file" is refused). layer(), has_layer() and
                           g.layer_diff() show what the session changed. Refused with
                           --create-store and --read-only (--layer-store keeps a layer).
        --layer-store <DIR>
                           Run on the layer kept DURABLY in the layer store DIR over the
                           --graph (not covered by the compatibility policy): the base is a Store (opened read-only,
                           without its lock) or a .gsnap, never written; every commit goes to
                           DIR's write-ahead log before it returns. DIR holds only the layer's
                           changes and opens only over the base it was created over (another
                           base exits 1 naming both). --create-store creates DIR (with
                           --on-damage); --read-only opens it read-only. Implies --layer.
        --on-damage <P>    With --create-store: the damage policy of the new store, fixed for
                           its life: "maintenance" (the default: damage found on disk while it
                           is open makes it read-only) or "continue" (it keeps committing and
                           reports the damage).
    -e, --eval <SCRIPT>    Evaluate SCRIPT. May be repeated; scripts share one scope and are
                           evaluated in order, each result printed on its own.
    -i, --in, -            Read the script to evaluate from stdin. Used implicitly when stdin is
                           not a terminal.
    -f, --format <FORMAT>  Default visualizer for results rendered without a data terminal:
                           auto, table, markdown, json, jsonschema, mermaid, plantuml, tree.
    -t, --timeout <MS>     Default evaluationTimeout in milliseconds for every traversal, and
                           the budget of each script as a whole. A query overrides it with
                           g.with("evaluationTimeout", ms). 0 or no flag: no timeout.
        --max-rows <N>     Show at most N top-level results (rows, traversers, list items) of a
                           displayed result; default 100. N >= 1.
        --max-items <N>    Show at most N items of every nested list or map inside a displayed
                           result; default 100. N >= 1.
        --no-limit         Show displayed results completely. Cannot be combined with
                           --max-rows or --max-items.
        --spelling <S>     Spelling of step names in .profile() and error messages: "snake"
                           (has_label(), the default) or "camel" (Gremlin hasLabel()). A query
                           overrides it with g.with("render.spelling", "camel"). In the REPL:
                           /set spelling camel.
        --safe-limits      Run scripts under the SAFE resource limits of the library (10M
                           operations, 16 MiB strings, 100k array/map items) instead of none.
        --max-operations <N>   Rhai operations one script may run (a `loop {}` stops here).
        --max-string-size <N>  Longest string a script or a step (replace(), concat(), ...) may
                           build, in bytes (script.max_string_size and the session default of
                           traversal.max_string_bytes).
        --max-array-size <N>   Largest array a script may build, in items.
        --max-map-size <N>     Largest map a script may build, in entries.
        --max-traversers <N>   Default traversal.max_traversers: traversers one step may leave
                           alive (the library default is 10M; this tool defaults to unlimited).
                           For the four --max-* script limits and this one, 0 means unlimited.
        --max-materialized-bytes <N>
                           Default traversal.max_materialized_bytes: the per-query memory
                           limit, the memory one query holds at once (the library default,
                           1 GiB, applies without it; 0 means unlimited). A query's own
                           g.with(...) overrides it.
        --max-value-depth <N>  Deepest nesting of arrays and maps in one value, for script
                           values (script.max_value_depth) and engine-built values
                           (traversal.max_value_depth); default 128, 0 means the default.
                           Never unlimited: deeper values would overflow the native stack.
        --memory-limit <BYTES|auto|none>
                           The process memory ceiling (memory.limit), ON by default: a query,
                           import or write that would take this process's live heap over it
                           fails with a "Resource limit 'memory.limit'" diagnostic and rolls
                           back, instead of the process being killed for lack of memory.
                           "auto" (the default) is the cgroup memory limit (Linux containers)
                           minus the headroom, else 80 % of the physical memory; "none" (or 0)
                           turns it off. One setting for the whole process, every graph and
                           (with --server) every session.
        --memory-headroom <BYTES>
                           What --memory-limit auto keeps free below a cgroup limit
                           (memory.headroom); default a tenth of the limit, at least 64 MiB.
        --server           DEV MODE, UNSTABLE, LOCAL ONLY: serve the graph of --graph and the
                           playground UI on http://127.0.0.1:<port>/ (the same UI as the
                           browser playground, with this process as its engine instead of
                           WebAssembly). Binds the loopback (127.0.0.1, and [::1] when
                           available; inside a container 0.0.0.0, see --host), no
                           authentication. With a Store
                           directory (--graph <dir>) every commit is persisted and the UI
                           shows the store (checkpoints, marks, snapshot downloads); otherwise
                           the graph lives in memory and "Save to file" writes it back to a
                           --graph file on request. The limit options
                           above (--timeout, --memory-limit, --memory-headroom, --safe-limits,
                           --max-operations, --max-traversers, --max-materialized-bytes, ...)
                           apply to every query it
                           runs; the display options (--format, --max-rows, --max-items,
                           --no-limit, --spelling) are refused (the UI sets them per query).
                           Store warnings (a failed automatic checkpoint, damage found) go
                           to stderr; GRAPHERSAL_LOG=off|error|warn|info|debug|trace sets
                           the level (default warn). Stop it with Ctrl+C.
        --workers <N>      With --server --read-only (the read-only serving mode): the worker
                           threads that run the queries of the playground pages and the MCP
                           clients in parallel, each with its own session over the same graph;
                           default the available parallelism.
        --queue <N>        With --server --read-only: the jobs that may wait for a worker;
                           default 4 x workers. A full queue answers 503 with Retry-After: 1.
        --queue-timeout <S>
                           With --server --read-only: the seconds a job may wait for a worker
                           (or for a slot of its client) before it is refused with 503 and
                           Retry-After: 1; default 10.
        --max-inflight-per-client <N>
                           With --server --read-only: the running and queued jobs of one client
                           (an MCP session, a browser page); more wait for a slot of their own
                           client, up to --queue-timeout. Default 4.
        --drain-timeout <S>
                           With --server --read-only: after SIGTERM, /readyz answers 503, no new
                           job is taken, and the running ones get this many seconds to finish
                           before they are cancelled and the process exits 0; default 20.
        --max-connections <N>
                           With --server: the requests handled at once (a thread each); beyond
                           it the server answers 503 with Retry-After: 1 at once (the health
                           probes are always answered). Default 512 in the read-only serving
                           mode, no cap otherwise.
        --port <N>         Port of --server; default 8080. 0 picks a free port (the address
                           is printed on stdout).
        --host <ADDR>      Address --server listens on: an IP address or a host name, e.g.
                           0.0.0.0 (every IPv4 interface), :: (every IPv6 interface),
                           192.168.1.5, localhost. Default 127.0.0.1 (this machine only), but
                           0.0.0.0 inside a container (/.dockerenv or /run/.containerenv
                           exists, or KUBERNETES_SERVICE_HOST is set), so docker run -p
                           8080:8080 ... works without flags. A
                           non-loopback address makes the server reachable from the network
                           WITHOUT authentication (a warning on stderr says so); requests
                           must then name the server by an IP address, localhost, a name
                           without a dot, the --host name, or an --allowed-host name.
        --allowed-host <NAME>
                           With --server: a further name requests may use (repeatable; also
                           GRAPHERSAL_ALLOWED_HOSTS, comma-separated): the public name of the
                           server behind a reverse proxy, e.g. kb.example.com. A Host header
                           naming it is served on any port, and an Origin of http:// or
                           https:// it is accepted (TLS ends at the proxy). Without it a fully
                           qualified name other than --host is refused with 403 (DNS-rebinding
                           protection).
        --ui-dir <DIR>     A directory whose files --server serves instead of the playground
                           UI embedded in the binary (a file missing there comes from the
                           embedded copy); default ./playground when it exists.
        --ui-profile <NAME|FILE>
                           With --server: the playground UI profile the pages show: a built-in
                           name (full, the default: the whole playground; demo) or a JSON file
                           holding a profile object (not covered by the compatibility policy; format in the book's Web
                           Playground page). Its tab modules are files of the UI: put them into
                           --ui-dir. An unknown name or an invalid object shows as an error in
                           the page.
        --mcp              With --server: also serve an MCP endpoint (Streamable HTTP) on
                           http://127.0.0.1:<port>/mcp, on the same graph and session as the
                           browser, for an AI agent (Claude Code: claude mcp add --transport
                           http graphersal http://127.0.0.1:<port>/mcp).
        --mcp-read-only    With --mcp: the agent may only read (no writing tools; a query that
                           would write is refused).
        --mcp-token <SECRET>
                           With --mcp: the agent must send "Authorization: Bearer <SECRET>".
        --mcp-query-tools  With --mcp: also offer every saved query as a tool of its own (its
                           name, description and parameters); for small curated catalogs.
                           list_saved_queries and run_saved_query are always offered.
        --mcp-instructions <FILE>
                           With --mcp: a UTF-8 text file (at most 20000 characters) appended
                           to the instructions the MCP server answers to initialize, under
                           "Notes from the operator of this server about this graph:" (what
                           the graph holds, which queries to prefer). Operator-trusted text.
                           The AI Chat does not use it: its own "system_prompt" does that.
        --mcp-max-chars <N>
                           With --mcp: the largest tool answer in characters (default 60000,
                           at least 1000). A longer answer keeps whole results only (valid
                           compact JSON) and ends with a note naming the next page's offset.
                           The client may limit tool output too (Claude Code: about 25000
                           tokens, MAX_MCP_OUTPUT_TOKENS), so raising this alone may not help.
        --mcp-config <FILE>
                           With --mcp: the operator's configuration of the endpoint, JSON:
                           {"server_name": "..", "instructions": {"mode": "builtin" | "append"
                           | "replace", "text": ".." | "file": ".."}, "tools": {"include":
                           [..], "exclude": [..], "overrides": {"<tool>": {"description":
                           ".."}}}, "saved_query_tools": {"folders": [..], "names": [..],
                           "exclude": [..], "paging_params": false},
                           "resources": [..], "answer_limit_chars": 30000}. Checked at start:
                           an unknown key or tool is an error (exit 2), a key starting with "_"
                           is a comment, relative paths resolve against the file, a writing
                           tool in "include" of a read-only server is an error. Setting the
                           same thing with a flag (--mcp-instructions, --mcp-query-tools,
                           --mcp-max-chars) and in the file is an error. graphersal mcp-cost
                           measures what a configuration costs. The AI Chat does not read it.
        --ai <FILE>        With --server: AI Chat (not covered by the compatibility policy), an LLM agent working on the
                           served graph. FILE is JSON: {"provider": "openai"|"anthropic",
                           "model": "<id>", "api_key_env": "<VARIABLE>", "base_url": null,
                           "read_only": false, "max_tool_calls_per_turn": 20,
                           "max_tokens": 4096}. "openai" is Chat Completions (OpenAI and
                           compatible servers: Azure, OpenRouter, Groq, Ollama, LM Studio,
                           vLLM through base_url). The key is read from the environment
                           variable api_key_env names and stays in this process.
        --admin-runs       With --server: run administration (not covered by the compatibility policy). GET /api/v1/admin/runs
                           lists every queued or running query of every client (pages, MCP
                           agents, the AI Chat) with the beginning of its text, and POST
                           /api/v1/admin/runs/cancel {"id": N} kills one; the playground shows a
                           "Runs" button. Off by default: query texts are other users' data.
        --admin-runs-token <SECRET>
                           With --admin-runs: every admin request must send the header
                           "X-Graphersal-Admin-Token: <SECRET>" (the playground asks for it).
        --repl             Start the REPL even when stdin is not a terminal: lines are read
                           without editing, commands (/help, /set ...) work, no history file
                           (for scripted sessions of the shell).
        --args-file <FILE> Read arguments from FILE (also written @FILE), once: a JSON object
                           whose keys are the long flag names without dashes, e.g.
                           {"graph": "data.gstore", "server": true, "port": 8080, "mcp": true,
                           "eval": ["g.v().count()"], "_comment": "ignored"}. A switch is
                           true (false = absent), a repeatable flag (eval) takes a
                           string or an array, numbers are written as numbers. Relative paths
                           resolve against the file's directory. The command line wins: a flag
                           given there replaces the file's, a repeatable one adds to it. An
                           unknown key is an error (exit 2); a key starting with "_" is a
                           comment. The file may not name another args file.
    -h, --help             Print this help and exit.
    -V, --version          Print the version and exit.

RESOURCE LIMITS:
    graphersal is a trusted local tool, so scripts run without resource limits by default. Use
    --safe-limits, or any --max-* flag, to bound a script; a limit hit stops the script with a
    "Resource limit '...' exceeded" diagnostic and exit code 1. In the REPL, /set max-operations
    <n> (and max-string-size, max-array-size, max-map-size, max-value-depth) changes the limit,
    /set safe-limits applies the SAFE defaults. Scripts run on a thread with a 64 MiB stack, so
    the scripting engine's own recursion over deeply nested values has room.

DISPLAY LIMITS:
    Only display is bounded, never data: to_list(), next() and variables hold every result.
    A cut result prints a notice ("… showing the first 100 rows; more exist. ...") on stderr,
    so stdout stays clean for pipes and --format json stays valid JSON; the exit code stays 0.
    A single call overrides the limits with g.v().to_table(#{max_rows: 20}) or
    g.v().to_json(#{no_limit: true}).

EXIT CODES:
    0  every script evaluated successfully
    1  a script failed to evaluate (diagnostic on stderr)
    2  invalid invocation: unknown option, or a graph or schema file that could not be loaded
       (exit 1 when the --graph data violates the --schema, or a --graph store cannot be
       opened: in use by another writer, damaged, an older format)
    141 stdout was closed before every result was written (`graphersal -e .. | head -1`):
       the run stops quietly at the next script; a failing script keeps its own code.
       Output is never a panic: a closed stderr only loses the diagnostics.

NOTE:
    Built with exact per-step memory tracking (the `alloc-tracking` feature): `.profile()`'s
    `Mem` column reports real allocator bytes, not estimates. `g.memory_usage()` reports a
    graph's own footprint directly and is unaffected by this feature either way.

EXAMPLES:
    echo 'g.v().values("age").max().next()' | graphersal --in --graph modern
    graphersal --graph modern -e 'g.v().has_label("person").count().next()'
    graphersal --graph ./mygraph.graphml -e 'g.infer_schema()' --format mermaid
    graphersal --graph ./data.graphml --schema ./schema.json --schema-mode closed -e 'g.v()'
    graphersal --graph ./tinkerpop-modern.json -e 'g.v().has_label("person").count().next()'
    graphersal --graph large --timeout 50 -e 'g.v().out().out().out().count().next()'
    graphersal -e 'g.memory_usage()'
    graphersal --max-operations 1000000 -e 'let n = 0; loop { n += 1; }'
    graphersal --graph large --no-limit -e 'g.v()' > all_vertices.txt
    graphersal --graph large --memory-limit 2000000000 -e 'g.v().out().out().fold()'
    graphersal --graph ./mygraph.json --server --port 8080      # then open http://localhost:8080/
    graphersal --graph ./mygraph.json --server --host 0.0.0.0  # reachable from the network (no auth!)
    graphersal store create data/ --from modern && graphersal --graph data/ --server
    graphersal --args-file args-dev-server.json --port 9000     # the file, with the port replaced
    graphersal embed-model download minishlab/potion-base-8M
    graphersal embed-model import minishlab/potion-base-8M --into data/ --default
    graphersal --graph data/ -e 'g.v().values("name").embed().to_list()'
"#;

/// What the process should do once the command line has been parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Start the interactive REPL.
    Repl,
    /// Evaluate the collected scripts and exit.
    Eval,
    /// Print usage and exit.
    Help,
    /// Print the version and exit.
    Version,
    /// Run the DEV server (`--server`): the playground UI over HTTP on 127.0.0.1.
    Server,
}

/// The graph a session is started against.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GraphSpec {
    /// The TinkerPop Modern sample graph (6 vertices, 6 edges).
    #[default]
    Modern,
    /// An empty graph, to be populated by the script itself.
    Empty,
    /// The generated ~110k element benchmark graph.
    Large,
    /// The filesystem-like `file_tree` sample graph (37 vertices, 38 edges).
    FileTree,
    /// A graph imported from a GraphSON or GraphML file (chosen by the extension).
    File(String),
    /// A Store directory (`graphersal store create <dir>`): opened read-write with its lock,
    /// every commit goes to its write-ahead log.
    Store(String),
}

/// Why a graph could not be prepared for a session: the diagnostic and the exit code
/// ([`EXIT_USAGE_ERROR`] for an unreadable or invalid file, [`EXIT_QUERY_ERROR`] for data that
/// violates the `--schema`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartError {
    /// The process exit code.
    pub code: i32,
    /// The diagnostic, for stderr.
    pub message: String,
}

impl StartError {
    /// An invalid invocation or file ([`EXIT_USAGE_ERROR`]).
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE_ERROR,
            message: message.into(),
        }
    }

    /// An operation that failed on a valid invocation, such as a store that cannot be opened
    /// (in use, damaged, ...) ([`EXIT_QUERY_ERROR`]).
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_QUERY_ERROR,
            message: message.into(),
        }
    }

    /// Data that violates the `--schema` ([`EXIT_QUERY_ERROR`]).
    pub fn violation(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_QUERY_ERROR,
            message: message.into(),
        }
    }
}

impl From<String> for StartError {
    fn from(message: String) -> Self {
        Self::usage(message)
    }
}

/// `--schema FILE [--schema-mode MODE]`: the schema file for the `--graph`, and the mode that
/// overrides the file's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaSource {
    /// The schema file (the schema format, JSON).
    pub path: String,
    /// `--schema-mode`: replaces the file's `mode`.
    pub mode: Option<SchemaMode>,
}

impl SchemaSource {
    /// Reads and parses the schema file, with `--schema-mode` applied. A failure names the
    /// schema file (exit code [`EXIT_USAGE_ERROR`]).
    pub fn read(&self) -> Result<GraphSchema, StartError> {
        let text = std::fs::read_to_string(&self.path).map_err(|err| {
            StartError::usage(format!(
                "Error: cannot read the schema file '{}': {err}",
                self.path
            ))
        })?;
        let schema = GraphSchema::from_json(&text).map_err(|err| {
            StartError::usage(format!(
                "Schema file '{}': {}",
                self.path,
                graphersal::error::format_diagnostic(&err)
            ))
        })?;
        Ok(match self.mode {
            Some(mode) => schema.with_mode(mode),
            None => schema,
        })
    }
}

/// The refusal of `--schema` with a graph that carries its own schema (`what`: "a Store", "a
/// packed snapshot").
fn schema_refused(path: &str, what: &str) -> String {
    format!(
        "--schema does not apply to '{path}': {what} carries its own schema\nHelp: drop \
         --schema and change the stored schema with g.set_schema(...) or g.patch_schema(...)"
    )
}

/// A graph ready for a session: shared, and the Store that keeps it when it came from one.
pub struct Opened {
    /// The graph: a [`Graph`] of the loaded data, or with `--layer` a layer over it
    /// ([`GraphSpec::open_layer`]).
    pub graph: Arc<dyn SessionGraph>,
    /// The open Store of a `--graph <dir>`; close it (or drop it) when the session ends.
    pub store: Option<Arc<graphersal::persist::Store>>,
    /// The open layer store of `--layer-store` (its graph is [`Self::graph`]); close it (or
    /// drop it) when the session ends.
    pub layer_store: Option<Arc<graphersal::persist::Store<LayeredGraph>>>,
}

impl Opened {
    /// The graph alone, without a Store.
    fn graph(graph: Arc<dyn SessionGraph>) -> Self {
        Opened {
            graph,
            store: None,
            layer_store: None,
        }
    }

    /// The Store a signal or the end of the session closes: the plain store, or the layer
    /// store.
    pub fn closing_store(&self) -> Option<Arc<dyn crate::signals::ClosingStore>> {
        match (&self.store, &self.layer_store) {
            (Some(store), _) => Some(store.clone()),
            (None, Some(store)) => Some(store.clone()),
            (None, None) => None,
        }
    }

    /// Closes the Store (a clean close: the WAL synced, the store marked closed).
    pub fn close(self) {
        if let Some(store) = self.closing_store()
            && let Err(err) = store.shutdown()
        {
            errln!("{}", graphersal::error::format_diagnostic(&err));
        }
    }

    /// Closes the Store cleanly on SIGINT/SIGTERM (exits with `exit_code` afterwards). Without
    /// a Store a signal ends the process by its default action, except as PID 1 (a container's
    /// first process ignores SIGTERM without a handler): there it exits with
    /// [`crate::signals::EXIT_INTERRUPTED`].
    pub fn close_on_signal(&self, cancel: Option<graphersal::exec::CancelToken>, exit_code: i32) {
        match self.closing_store() {
            Some(store) => crate::signals::close_store_on_signal(store, cancel, exit_code),
            None => crate::signals::exit_on_signal_as_pid1(),
        }
    }
}

/// Why [`GraphSpec::open`] could not open a Store read-write.
enum StoreOpenError {
    /// The store may not be written by this process (no permission, a read-only file
    /// system): the I/O error's text. `--graph` falls back to a read-only open.
    NotWritable(String),
    /// Any other failure.
    Other(StartError),
}

impl From<StartError> for StoreOpenError {
    fn from(err: StartError) -> Self {
        StoreOpenError::Other(err)
    }
}

impl From<String> for StoreOpenError {
    fn from(message: String) -> Self {
        StoreOpenError::Other(message.into())
    }
}

/// Loads the Store at `path` read-only (`--read-only`, or a store this process may not write):
/// the latest state, without its lock and without writing anything into it
/// ([`graphersal::persist::Store::open_read_only`]; an interrupted last write is ignored, not
/// cut), with its embedding models registered and every write refused ([`refuse_writes`]).
fn open_store_read_only(path: &str) -> Result<Opened, StartError> {
    let graph = load_store_read_only(path, "--read-only")?;
    refuse_writes(&graph)?;
    Ok(Opened::graph(Arc::new(graph)))
}

/// The graph of the Store at `path` loaded read-only, its models registered, writes not
/// refused yet ([`open_store_read_only`]; the base of a `--layer`). `flag` is the option that
/// asked for it, named when `path` is not a store.
fn load_store_read_only(path: &str, flag: &str) -> Result<Graph, StartError> {
    use graphersal::persist::{RecoveryTarget, Store};
    let format = |err: graphersal::persist::PersistError| {
        StartError::failed(graphersal::error::format_diagnostic(&err))
    };
    if !Store::is_store(path).map_err(format)? {
        return Err(StartError::failed(format!(
            "Error: '{path}' is not a Graphersal store (no GRAPH file)\n{}",
            crate::out::Note::new(format!("{flag} opens an existing store; create one first"))
                .command(
                    "create the store",
                    format!("graphersal store create {path}")
                )
                .help()
        )));
    }
    let recovered = Store::open_read_only(path, RecoveryTarget::Latest).map_err(format)?;
    // The models of the recovered position serve its queries.
    let graph = recovered.into_graph();
    let models = Store::models_dir(path).map_err(format)?;
    let notes = store_model_notes(path, &models);
    serve_models(models, format!("stored in {path}"), notes);
    Ok(graph)
}

/// The commit hook of `--read-only`: vetoes every unit that changes something (data, schema,
/// catalog), so every front end (queries, the dev server's API, MCP, the REPL) refuses writes
/// with one diagnostic.
struct ReadOnlyGraph;

impl graphersal::changes::CommitHook for ReadOnlyGraph {
    fn name(&self) -> &str {
        "read-only"
    }

    fn before_commit(
        &mut self,
        _: &graphersal::changes::ChangeSet,
    ) -> Result<(), graphersal::changes::HookError> {
        Err(Box::new(
            graphersal::changes::HookRefusal::new(
                "the graph is served read-only: writes are refused",
                "Run reading queries only; to change the data, start graphersal without \
                 --read-only on a copy the process may write.",
            )
            .with_code(graphersal::error::ErrorCode::READ_ONLY),
        ))
    }
}

/// Makes `graph` refuse every write ([`ReadOnlyGraph`]).
fn refuse_writes<S: graphersal::prelude::GraphStorage>(graph: &Graph<S>) -> Result<(), StartError> {
    graph
        .write_checked()
        .and_then(|mut graph| graph.register_commit_hook(Box::new(ReadOnlyGraph)))
        .map_err(|err| StartError::failed(graphersal::error::format_diagnostic(&err)))
}

impl GraphSpec {
    /// Resolves a `--graph` argument: a known sample name, otherwise a file path.
    pub fn parse(spec: &str) -> Self {
        match spec.to_ascii_lowercase().as_str() {
            "modern" | "tinkerpop_modern" | "tinkerpop-modern" => GraphSpec::Modern,
            "empty" | "new" => GraphSpec::Empty,
            "large" | "large_110k" => GraphSpec::Large,
            "tree" | "file_tree" | "file-tree" => GraphSpec::FileTree,
            // A directory, or a missing path without a file extension: a Store directory; a
            // single-file store (an existing one, or any path ending in .gstore).
            _ if std::path::Path::new(spec).is_dir()
                || spec.ends_with('/')
                || (!std::path::Path::new(spec).exists()
                    && std::path::Path::new(spec).extension().is_none())
                || std::path::Path::new(spec).extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case(graphersal::persist::SINGLE_FILE_EXTENSION)
                })
                // A file that cannot be read is opened as a store: the open names the read
                // error (a plain graph file would only be refused as unreadable later).
                || !matches!(graphersal::persist::SingleFileDir::is_single_file(spec), Ok(false)) =>
            {
                GraphSpec::Store(spec.to_string())
            }
            _ => GraphSpec::File(spec.to_string()),
        }
    }

    /// Materializes the graph, reporting an import failure as a formatted diagnostic.
    pub fn load(&self) -> Result<Graph, String> {
        match self {
            GraphSpec::Modern => Ok(GraphSource::tinkerpop_modern()),
            GraphSpec::Empty => Ok(GraphSource::empty()),
            GraphSpec::Large => Ok(GraphSource::large_110k()),
            GraphSpec::FileTree => Ok(GraphSource::file_tree()),
            GraphSpec::File(path) if GraphSource::is_graphson_path(path) => {
                let (graph, report) = graphersal::io::GraphSONImport::new()
                    .load_file(path)
                    .map_err(|err| graphersal::error::format_diagnostic(&err))?;
                // Skipped data is not a failure, but the user must see it: a note on stderr.
                if report.has_skips() {
                    errln!("note: GraphSON import of '{path}': {report}");
                }
                Ok(graph)
            }
            // A packed snapshot serves the embedding models it carries; what an earlier
            // release left (0.4.0 model rows, vectors without a rule, saved queries calling a
            // removed function) is a note, as `store create --from` prints it.
            GraphSpec::File(path) if GraphSource::is_snapshot_path(path) => {
                let (graph, report) = graphersal::persist::read_snapshot_file(
                    path,
                    &graphersal::persist::ReadOptions::new(),
                )
                .map_err(|err| graphersal::error::format_diagnostic(&err))?;
                if !report.models.is_empty() || !report.notes(path).is_empty() {
                    serve_models(
                        report.models.clone(),
                        format!("carried by {path}"),
                        report.notes(path),
                    );
                }
                Ok(graph)
            }
            GraphSpec::File(path) => GraphSource::from_file(path)
                .map_err(|err| graphersal::error::format_diagnostic(&err)),
            GraphSpec::Store(path) => Err(format!(
                "Error: '{path}' is a Store directory: it is opened with its lock, not loaded"
            )),
        }
    }

    /// Materializes the graph with the `--schema` applied (without one: [`Self::load`]). A
    /// GraphSON or GraphML file is imported into a new empty graph that stores the schema
    /// first, as one unit, so the declared logical types come back and the mode is enforced; a
    /// sample graph gets the schema set afterwards (validated against its data). A Store and a
    /// packed snapshot carry their own schema and are refused ([`Cli::parse`] refuses them
    /// already). Data that violates the schema is a [`StartError::violation`].
    pub fn load_with_schema(&self, schema: Option<&SchemaSource>) -> Result<Graph, StartError> {
        let Some(source) = schema else {
            return Ok(self.load()?);
        };
        let schema = source.read()?;
        let violation = |message: String| {
            StartError::violation(format!(
                "{message}\nnote: the --graph data does not fit the schema file '{}'",
                source.path
            ))
        };
        match self {
            GraphSpec::File(path) if GraphSource::is_snapshot_path(path) => {
                Err(StartError::usage(schema_refused(path, "a packed snapshot")))
            }
            GraphSpec::Store(path) => Err(StartError::usage(schema_refused(path, "a Store"))),
            GraphSpec::File(path) => {
                use graphersal::io::{GraphImport, IOError};
                let mut graph = GraphSource::empty();
                graph
                    .write()
                    .traversal_mut()
                    .set_schema(schema)
                    .map_err(|err| {
                        StartError::usage(graphersal::error::format_diagnostic(&*err))
                    })?;
                // Data that does not fit the schema is a violation; anything else (an
                // unreadable or malformed file) an invalid invocation.
                let failed = |err: IOError| {
                    let message = graphersal::error::format_diagnostic(&err);
                    match err {
                        IOError::Graph(_) | IOError::InvalidJsonValue { .. } => violation(message),
                        _ => StartError::usage(message),
                    }
                };
                if GraphSource::is_graphson_path(path) {
                    let report = graph.import_graphson(path).map_err(failed)?;
                    if report.has_skips() {
                        errln!("note: GraphSON import of '{path}': {report}");
                    }
                } else if GraphSource::is_graphml_path(path) {
                    graph.import_graphml(path).map_err(failed)?;
                } else {
                    // Not a graph file format: the loader's own diagnostic.
                    return Err(StartError::usage(self.load().err().unwrap_or_else(|| {
                        format!("Error: unsupported graph file format: '{path}'")
                    })));
                }
                Ok(graph)
            }
            GraphSpec::Modern | GraphSpec::Empty | GraphSpec::Large | GraphSpec::FileTree => {
                let graph = self.load()?;
                // A vector rule fills its vectors in the schema's unit, the whole graph locked:
                // the one warning text of the preview, before applying (book "Vector Rules").
                if let Ok(validation) = graph.read().traversal().validate_schema(&schema)
                    && let Some(warning) = validation.fill_warning()
                {
                    errln!("note: {}", warning.replace('\n', "\nnote: "));
                }
                graph
                    .write()
                    .traversal_mut()
                    .set_schema(schema)
                    .map_err(|err| violation(graphersal::error::format_diagnostic(&*err)))?;
                Ok(graph)
            }
        }
    }

    /// Opens the graph for a session: a Store directory is opened read-write (created first
    /// with `create`, with the damage policy `on_damage`), anything else is loaded with the
    /// `--schema` `schema` applied ([`Self::load_with_schema`]; a Store refuses it). What the
    /// Store's open did goes to stderr. An existing store with another damage policy than
    /// `on_damage` is refused: the policy is fixed when a store is created.
    pub fn open(
        &self,
        create: bool,
        on_damage: Option<graphersal::persist::DamagePolicy>,
        schema: Option<&SchemaSource>,
        read_only: bool,
    ) -> Result<Opened, StartError> {
        let GraphSpec::Store(path) = self else {
            let graph = self.load_with_schema(schema)?;
            if read_only {
                refuse_writes(&graph)?;
            }
            return Ok(Opened::graph(Arc::new(graph)));
        };
        if schema.is_some() {
            return Err(StartError::usage(schema_refused(path, "a Store")));
        }
        if read_only {
            open_store_read_only(path)
        } else {
            self.open_store_writable(path, create, on_damage)
        }
    }

    /// Opens the graph as the frozen base of a new, empty layer (`--layer`): the data is
    /// loaded as [`Self::load_with_schema`] loads it, a Store read-only without its lock
    /// (nothing in it is written; a layer is in memory only), and the session runs on a
    /// [`LayeredGraph`] over it: writes go to the layer, the base never changes. The layer is
    /// made through a [`LayerBase`], so the embedding models the base's database attached (a
    /// Store's, a `.gsnap`'s) serve it. A base the layer cannot carry (`LayeredGraph::over`
    /// refuses it) is an invalid invocation.
    pub fn open_layer(&self, schema: Option<&SchemaSource>) -> Result<Opened, StartError> {
        let base = self.layer_base(schema, "--layer")?;
        let layer: Graph<LayeredGraph> = base.new_layer().map_err(layer_refused("--layer"))?;
        Ok(Opened::graph(Arc::new(layer)))
    }

    /// The graph loaded as the frozen base of layers (`--layer`, `--layer-store`, `store ...
    /// --base`): as [`Self::load_with_schema`] loads it, a Store read-only without its lock
    /// (nothing in it is written), named after its source. The base keeps the embedding models
    /// its database attached (a Store's, a `.gsnap`'s), so its layers serve them. `flag` is the
    /// option that asked for it (named in the diagnostics). A graph a layer cannot carry is an
    /// invalid invocation.
    pub fn layer_base(
        &self,
        schema: Option<&SchemaSource>,
        flag: &str,
    ) -> Result<LayerBase, StartError> {
        let base = match self {
            GraphSpec::Store(path) => {
                if schema.is_some() {
                    return Err(StartError::usage(schema_refused(path, "a Store")));
                }
                load_store_read_only(path, flag)?
            }
            _ => self.load_with_schema(schema)?,
        };
        Ok(LayerBase::from_graph(base)
            .map_err(layer_refused(flag))?
            .with_name(match self {
                GraphSpec::File(path) | GraphSpec::Store(path) => path.as_str(),
                GraphSpec::Modern => "modern",
                GraphSpec::Empty => "empty",
                GraphSpec::Large => "large",
                GraphSpec::FileTree => "tree",
            }))
    }

    /// Opens the layer store `path` over this graph as its base (`--layer-store`): the base is
    /// loaded by [`Self::layer_base`] (a Store read-only without its lock, a `.gsnap`), and the
    /// store is opened read-write over it ([`Store::open_layer`]: recovery, its lock held,
    /// every commit durable in its WAL), created first with `create` (damage policy
    /// `on_damage`), or loaded read-only with `read_only` ([`Store::open_layer_read_only`]: no
    /// lock, nothing written, every write refused). A store that cannot be opened (another
    /// base: `LayerBaseMismatch`, a plain store, in use, damaged) is a failed operation (exit
    /// 1), as for a `--graph <dir>`.
    ///
    /// [`Store::open_layer`]: graphersal::persist::Store::open_layer
    /// [`Store::open_layer_read_only`]: graphersal::persist::Store::open_layer_read_only
    pub fn open_layer_store(
        &self,
        path: &str,
        create: bool,
        on_damage: Option<graphersal::persist::DamagePolicy>,
        read_only: bool,
    ) -> Result<Opened, StartError> {
        use graphersal::persist::{RecoveryTarget, Store, StoreOptions};
        let format = |err: graphersal::persist::PersistError| {
            StartError::failed(graphersal::error::format_diagnostic(&err))
        };
        let base = self.layer_base(None, "--layer-store")?;
        let is_store = Store::is_store(path).map_err(format)?;
        if read_only {
            if !is_store {
                return Err(StartError::failed(not_a_layer_store(path, false)));
            }
            let recovered =
                Store::<LayeredGraph>::open_layer_read_only(path, &base, RecoveryTarget::Latest)
                    .map_err(format)?;
            let graph = recovered.into_graph();
            refuse_writes(&graph)?;
            return Ok(Opened::graph(Arc::new(graph)));
        }
        let backup = if is_store {
            Store::backup_marker_dir(path).ok().flatten()
        } else {
            None
        };
        let store = if let Some(marker) = backup {
            // A backup of a layer store opens read-only over the same base (it is restored
            // with `store restore`).
            let store = Store::<LayeredGraph>::open_layer_backup(path, &base, StoreOptions::new())
                .map_err(format)?;
            crate::out::print_note(
                "note",
                &crate::out::Note::new(format!(
                    "{path} is a BACKUP of a layer store: opened READ-ONLY, writes are refused"
                ))
                .detail("backup", format!("up to commit {}", marker.commit_seq))
                .detail("taken", crate::store_cmd::format_time(marker.taken_at))
                .command(
                    "make it the live layer store",
                    format!("graphersal store restore {path}"),
                )
                .text(),
            );
            store
        } else if is_store {
            let store = Store::<LayeredGraph>::open_layer(path, &base, StoreOptions::new())
                .map_err(format)?;
            if let Some(wanted) = on_damage
                && store.damage_policy().map_err(format)? != wanted
            {
                let have = store.damage_policy().map_err(format)?;
                drop(store);
                return Err(StartError::failed(format!(
                    "Error: the layer store {path} exists with the damage policy \"{have}\"; \
                     --on-damage {wanted} applies only to a store being created\n{}",
                    crate::out::Note::new(
                        "the damage policy is fixed when a store is created and never changes; \
                         drop --on-damage, or create a new layer store with it"
                    )
                    .command(
                        "see the store's damage policy",
                        format!("graphersal store info {path}")
                    )
                    .help()
                )));
            }
            print_unclean_close(path, store.open_report());
            store
        } else if create {
            if let Some(refusal) = crate::store_cmd::create_refusal(path) {
                return Err(StartError::failed(refusal));
            }
            let policy = on_damage.unwrap_or_default();
            let store = Store::<LayeredGraph>::create_layer(
                path,
                &base,
                StoreOptions::new().with_damage_policy(policy),
            )
            .map_err(format)?;
            let mut note = crate::out::Note::new(format!("created the layer store {path}"))
                .detail("base", base.name());
            if let Some(identity) = base.base_ref() {
                note = note.detail("base identity", identity.to_string());
            }
            crate::out::print_note(
                "note",
                &note.detail("damage policy", policy.to_string()).text(),
            );
            store
        } else {
            return Err(StartError::failed(not_a_layer_store(path, true)));
        };
        for warning in &store.open_report().warnings {
            errln!("warning: {warning}");
        }
        let store = Arc::new(store);
        let graph: Arc<Graph<LayeredGraph>> = store.graph().clone();
        Ok(Opened {
            graph,
            store: None,
            layer_store: Some(store),
        })
    }

    /// [`Self::open`] of a Store read-write, falling back to read-only when this process may
    /// not write it.
    fn open_store_writable(
        &self,
        path: &str,
        create: bool,
        on_damage: Option<graphersal::persist::DamagePolicy>,
    ) -> Result<Opened, StartError> {
        match self.open_store(path, create, on_damage) {
            // A store this process may not write (no permission, a read-only file system such
            // as a `:ro` container mount) is served read-only instead of not at all.
            Err(StoreOpenError::NotWritable(message)) if !create => {
                crate::out::print_note(
                    "note",
                    &crate::out::Note::new(format!(
                        "the store {path} cannot be opened for writing: serving it READ-ONLY, \
                         writes are refused"
                    ))
                    .detail("why", message.as_str())
                    .detail(
                        "help",
                        "pass --read-only to say so, or make the store writable for this user",
                    )
                    .text(),
                );
                open_store_read_only(path)
            }
            Err(StoreOpenError::NotWritable(message)) => Err(StartError::failed(message)),
            Err(StoreOpenError::Other(err)) => Err(err),
            Ok(opened) => Ok(opened),
        }
    }

    /// [`Self::open`] of a Store read-write.
    fn open_store(
        &self,
        path: &str,
        create: bool,
        on_damage: Option<graphersal::persist::DamagePolicy>,
    ) -> Result<Opened, StoreOpenError> {
        use graphersal::persist::{Store, StoreOptions};
        // A store that cannot be opened (in use, damaged, an older format, ...) is a failed
        // operation (exit 1), not an invalid invocation.
        let format = |err: graphersal::persist::PersistError| {
            StartError::failed(graphersal::error::format_diagnostic(&err))
        };
        let store = if Store::is_store(path).map_err(format)? {
            // A backup opens read-only (it is restored with `store restore`).
            match Store::backup_marker_dir(path) {
                Ok(Some(marker)) => {
                    let store = Store::open_backup(path, StoreOptions::new()).map_err(format)?;
                    crate::out::print_note(
                        "note",
                        &crate::out::Note::new(format!(
                            "{path} is a BACKUP: opened READ-ONLY, writes are refused"
                        ))
                        .detail("backup", format!("up to commit {}", marker.commit_seq))
                        .detail("taken", crate::store_cmd::format_time(marker.taken_at))
                        .command(
                            "make it the live store",
                            format!("graphersal store restore {path}"),
                        )
                        .command(
                            "or make a writable copy",
                            format!("graphersal store fork {path} <new_dir>"),
                        )
                        .text(),
                    );
                    store
                }
                _ => {
                    let store =
                        Store::open(path, StoreOptions::new()).map_err(|err| match &err {
                            graphersal::persist::PersistError::Io { source, .. }
                                if matches!(
                                    source.kind(),
                                    io::ErrorKind::PermissionDenied
                                        | io::ErrorKind::ReadOnlyFilesystem
                                ) =>
                            {
                                StoreOpenError::NotWritable(source.to_string())
                            }
                            _ => StoreOpenError::Other(format(err)),
                        })?;
                    if let Some(wanted) = on_damage
                        && store.damage_policy().map_err(format)? != wanted
                    {
                        let have = store.damage_policy().map_err(format)?;
                        drop(store);
                        return Err(format!(
                            "Error: the store {path} exists with the damage policy \"{have}\"; \
                             --on-damage {wanted} applies only to a store being created\n{}",
                            crate::out::Note::new(
                                "the damage policy is fixed when a store is created and never \
                                 changes; drop --on-damage, or create a new store with it"
                            )
                            .command(
                                "see the store's damage policy",
                                format!("graphersal store info {path}")
                            )
                            .help()
                        )
                        .into());
                    }
                    store
                }
            }
        } else if create {
            if let Some(refusal) = crate::store_cmd::create_refusal(path) {
                return Err(StartError::failed(refusal).into());
            }
            let policy = on_damage.unwrap_or_default();
            let store = Store::create(path, StoreOptions::new().with_damage_policy(policy))
                .map_err(format)?;
            crate::out::print_note(
                "note",
                &crate::out::Note::new(format!("created the store {path}"))
                    .detail("damage policy", policy.to_string())
                    .text(),
            );
            store
        } else {
            return Err(format!(
                "Error: '{path}' is not a Graphersal store (no GRAPH file)\n{}",
                crate::out::Note::new("create one, or add --create-store to create it now")
                    .command(
                        "create the store",
                        format!("graphersal store create {path}")
                    )
                    .help()
            )
            .into());
        };
        let report = store.open_report();
        if let Some(damage) = store.maintenance() {
            errln!(
                "warning: the store {path} has DAMAGE and opened READ-ONLY in maintenance mode: \
                 queries read the intact data, writes are refused.\n{damage}{}",
                crate::out::Note::new(
                    "repair it into a new directory (the damaged files stay untouched), or \
                     restore a backup"
                )
                .command(
                    "build a repaired copy in a new directory",
                    format!("graphersal store repair {path} --to <new_dir>")
                )
                .help()
            );
        } else {
            print_unclean_close(path, report);
        }
        if let Some(note) = crate::store_cmd::graph_file_repaired_note(path, &store) {
            crate::out::print_note("note", &note);
        }
        for warning in &report.warnings {
            errln!("warning: {warning}");
        }
        let models = store.models().map_err(format)?;
        let notes = store_model_notes(path, &models);
        serve_models(models, format!("stored in {path}"), notes);
        let graph: Arc<Graph> = store.graph().clone();
        Ok(Opened {
            graph,
            store: Some(Arc::new(store)),
            layer_store: None,
        })
    }
}

/// The note of a store whose last close was not clean (what the open recovered); nothing
/// after a clean close.
fn print_unclean_close(path: &str, report: &graphersal::persist::OpenReport) {
    if report.clean_close {
        return;
    }
    let mut note =
        crate::out::Note::new(format!("the store {path} was not closed cleanly last time"))
            .detail("recovered to", format!("commit {}", report.commit_seq))
            .detail("commits replayed", report.commits_replayed.to_string());
    if let Some(torn) = report.torn_tail {
        note = note.detail(
            "interrupted last write",
            format!("{} bytes cut", torn.bytes),
        );
    }
    crate::out::print_note("note", &note.text());
}

/// The refusal of a `--layer-store` path that is not a store (`create`: say how to create it).
fn not_a_layer_store(path: &str, create: bool) -> String {
    let note = if create {
        crate::out::Note::new("add --create-store to create the layer store over the --graph now")
            .command(
                "create it",
                format!("graphersal --graph <base> --layer-store {path} --create-store"),
            )
    } else {
        crate::out::Note::new("a read-only open needs an existing layer store")
    };
    format!(
        "Error: '{path}' is not a Graphersal store (no GRAPH file)\n{}",
        note.help()
    )
}

/// The refusal of a base a layer cannot carry (vector rules, a unique index, ...): the
/// engine's diagnostic and how to use the graph instead (`flag`: the option that asked).
fn layer_refused(flag: &str) -> impl Fn(graphersal::error::GraphError) -> StartError + '_ {
    move |err| {
        StartError::usage(format!(
            "{}\nnote: {flag} cannot run over this graph yet; run without {flag} to use it \
             directly",
            graphersal::error::format_diagnostic(&err)
        ))
    }
}

/// A parsed command line.
#[derive(Debug, Clone)]
pub struct Cli {
    /// What to do: run the REPL, evaluate scripts, or print help / version.
    pub mode: Mode,
    /// The graph the session runs against.
    pub graph: GraphSpec,
    /// `--schema` (with `--schema-mode`): the schema file applied to the `--graph`.
    pub schema: Option<SchemaSource>,
    /// Default visualizer for results that are not produced by a data terminal.
    pub format: VisualizeFormat,
    /// Scripts collected from `--eval` and from positional arguments, in order.
    pub scripts: Vec<String>,
    /// Whether a script is to be read from stdin.
    pub read_stdin: bool,
    /// `--repl`: run the REPL even when stdin is not a terminal.
    pub repl: bool,
    /// Default `evaluationTimeout` in milliseconds from `--timeout`; `None` means no timeout.
    pub timeout_ms: Option<u64>,
    /// `--max-rows`; `None` keeps [`DEFAULT_MAX_ROWS`].
    pub max_rows: Option<usize>,
    /// `--max-items`; `None` keeps [`DEFAULT_MAX_ITEMS`].
    pub max_items: Option<usize>,
    /// `--no-limit`: show displayed results completely.
    pub no_limit: bool,
    /// `--safe-limits`: run scripts under the SAFE [`ScriptLimits::default`] instead of none.
    pub safe_limits: bool,
    /// `--max-operations`; `0` means unlimited.
    pub max_operations: Option<u64>,
    /// `--max-string-size`; `0` means unlimited.
    pub max_string_size: Option<usize>,
    /// `--max-array-size`; `0` means unlimited.
    pub max_array_size: Option<usize>,
    /// `--max-map-size`; `0` means unlimited.
    pub max_map_size: Option<usize>,
    /// `--max-traversers`: the `traversal.max_traversers` default of the session.
    pub max_traversers: Option<u64>,
    /// `--max-materialized-bytes`: the `traversal.max_materialized_bytes` default of the
    /// session; `0` means unlimited.
    pub max_materialized_bytes: Option<u64>,
    /// `--max-value-depth`: `ScriptLimits::max_value_depth` and the `traversal.max_value_depth`
    /// default of the session; `0` means the default.
    pub max_value_depth: Option<usize>,
    /// `--spelling`: the spelling of step names in diagnostics (`render.spelling`).
    pub spelling: Spelling,
    /// `--memory-limit`: the process memory ceiling ([`Cli::apply_memory_limit`]); `None`: not
    /// given, the library default (`auto`) stays.
    pub memory_limit: Option<MemoryLimit>,
    /// `--memory-headroom`: the headroom of `auto` below a cgroup limit.
    pub memory_headroom: Option<u64>,
    /// `--port`: the port of the dev server ([`Mode::Server`]); `0` picks a free one.
    pub port: u16,
    /// `--host`: the address the dev server binds (an IP address or a host name); `None` is
    /// the loopback, or `0.0.0.0` inside a container.
    pub host: Option<String>,
    /// `--allowed-host` (repeatable): further names requests may use for the dev server (the
    /// public names behind a reverse proxy); `GRAPHERSAL_ALLOWED_HOSTS` is added when it starts.
    pub allowed_hosts: Vec<String>,
    /// `--ui-dir`: a directory whose files the dev server serves over the embedded playground
    /// UI; `None` is [`DEFAULT_UI_DIR`] when it exists, else the embedded UI alone.
    pub ui_dir: Option<String>,
    /// `--ui-profile`: the playground UI profile the dev server's pages show (`GET /api/info`
    /// `ui_profile`): a built-in profile's name as a JSON string, or the profile object read
    /// from a file; `None`: the built-in `full` profile (the playground as it always was).
    pub ui_profile: Option<serde_json::Value>,
    /// `--create-store`: a `--graph <dir>` that is not a store yet is created.
    pub create_store: bool,
    /// `--on-damage`: the damage policy of a store `--create-store` creates.
    pub on_damage: Option<graphersal::persist::DamagePolicy>,
    /// `--read-only`: the graph refuses every write; a Store is loaded without its lock and
    /// nothing in it is written (`GraphSpec::open`).
    pub read_only: bool,
    /// `--layer`: the session runs on an empty layer over the `--graph`, which becomes its
    /// frozen base (`GraphSpec::open_layer`); writes stay in memory.
    pub layer: bool,
    /// `--layer-store`: the layer store the session runs on, over the `--graph` as its base
    /// (`GraphSpec::open_layer_store`); commits are durable in it. Implies `layer`.
    pub layer_store: Option<String>,
    /// `--mcp`:the dev server also serves the MCP endpoint `POST /mcp`.
    pub mcp: bool,
    /// `--mcp-read-only`: the MCP endpoint offers no writing tool and refuses writing queries.
    pub mcp_read_only: bool,
    /// `--mcp-token`: the bearer token every MCP request must carry.
    pub mcp_token: Option<String>,
    /// `--mcp-query-tools`: the MCP endpoint also lists every saved query as a tool.
    pub mcp_query_tools: bool,
    /// `--admin-runs`: the dev server answers the run administration (`/api/v1/admin/runs`).
    pub admin_runs: bool,
    /// `--admin-runs-token`: the token every run administration request must carry.
    pub admin_runs_token: Option<String>,
    /// `--mcp-max-chars`: the largest MCP tool answer in characters (`None`: the default).
    pub mcp_max_chars: Option<usize>,
    /// `--ai`: the AI Chat configuration file of the dev server.
    pub ai: Option<String>,
    /// `--mcp-instructions`: the TEXT of the operator's file, appended to the MCP server
    /// instructions (read and checked while parsing).
    pub mcp_instructions: Option<String>,
    /// `--workers`: the worker threads of the read-only serving mode (`--server --read-only`);
    /// `None`: the available parallelism.
    pub workers: Option<usize>,
    /// `--queue`: the jobs that may wait for a worker in the read-only serving mode; `None`:
    /// four per worker.
    pub queue: Option<usize>,
    /// `--queue-timeout`: the seconds a job may wait for a worker (or for a slot of its client)
    /// before it is refused with 503; `None`: [`DEFAULT_QUEUE_TIMEOUT_S`].
    pub queue_timeout_s: Option<u64>,
    /// `--max-connections`: the requests the server handles at once (one thread each); beyond
    /// it the accept loop answers 503. `None`: [`DEFAULT_MAX_CONNECTIONS`] in the read-only
    /// serving mode, no cap otherwise.
    pub max_connections: Option<usize>,
    /// `--max-inflight-per-client`: the running and queued jobs of one client (an MCP session,
    /// a browser tab) in the read-only serving mode; `None`:
    /// [`DEFAULT_MAX_INFLIGHT_PER_CLIENT`].
    pub max_inflight_per_client: Option<usize>,
    /// `--drain-timeout`: the seconds running jobs may take to finish after SIGTERM in the
    /// read-only serving mode; `None`: [`DEFAULT_DRAIN_TIMEOUT_S`].
    pub drain_timeout_s: Option<u64>,
    /// Whether `--timeout` was given at all (`--timeout 0` turns the read-only serving mode's
    /// default timeout off).
    pub timeout_given: bool,
    /// `--mcp-config`: the operator's MCP configuration, read and checked while parsing, with
    /// the shorthand flags (`--mcp-instructions`, `--mcp-query-tools`, `--mcp-max-chars`)
    /// folded in.
    #[cfg(feature = "dev-server")]
    pub mcp_config: Option<graphersal_mcp::McpConfig>,
}

/// Default port of `--server`.
pub const DEFAULT_PORT: u16 = 8080;
/// Default `--queue-timeout` of the read-only serving mode, in seconds.
pub const DEFAULT_QUEUE_TIMEOUT_S: u64 = 10;
/// Default `--max-connections` of the read-only serving mode.
pub const DEFAULT_MAX_CONNECTIONS: usize = 512;
/// Default `--max-inflight-per-client` of the read-only serving mode.
pub const DEFAULT_MAX_INFLIGHT_PER_CLIENT: usize = 4;
/// Default `--drain-timeout` of the read-only serving mode, in seconds.
pub const DEFAULT_DRAIN_TIMEOUT_S: u64 = 20;
/// Default `--timeout` of the read-only serving mode, in milliseconds.
pub const SERVING_TIMEOUT_MS: u64 = 30_000;
/// Default `--max-materialized-bytes` of the read-only serving mode (the per-query memory
/// limit): 500 MiB.
pub const SERVING_MAX_MATERIALIZED_BYTES: u64 = 500 * 1024 * 1024;
/// Default `--ui-dir`: the playground directory of a repository checkout, relative to the
/// current directory; used only when it exists (the embedded UI serves everything else).
#[cfg_attr(not(feature = "dev-server"), allow(dead_code))]
pub const DEFAULT_UI_DIR: &str = "playground";

/// A `--memory-limit` value: the library's process memory ceiling setting.
pub use graphersal::exec::MemoryLimit;

/// Parses a `--memory-limit` value: a byte count, `auto` or `none` (`0` is `none`, like the
/// `--max-*` flags).
pub fn parse_memory_limit(raw: &str) -> Result<MemoryLimit, String> {
    if raw.trim() == "0" {
        return Ok(MemoryLimit::Unlimited);
    }
    raw.parse::<MemoryLimit>().map_err(|_| {
        format!(
            "Invalid --memory-limit value: {raw}. Expected a number of bytes, \"auto\" or \
             \"none\" (0 means none)"
        )
    })
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            mode: Mode::Repl,
            graph: GraphSpec::default(),
            schema: None,
            format: VisualizeFormat::Auto,
            scripts: vec![],
            read_stdin: false,
            repl: false,
            timeout_ms: None,
            max_rows: None,
            max_items: None,
            no_limit: false,
            safe_limits: false,
            max_operations: None,
            max_string_size: None,
            max_array_size: None,
            max_map_size: None,
            max_traversers: None,
            max_materialized_bytes: None,
            max_value_depth: None,
            spelling: Spelling::default(),
            memory_limit: None,
            memory_headroom: None,
            port: DEFAULT_PORT,
            host: None,
            ui_dir: None,
            ui_profile: None,
            create_store: false,
            read_only: false,
            layer: false,
            layer_store: None,
            on_damage: None,
            mcp: false,
            mcp_read_only: false,
            mcp_token: None,
            mcp_query_tools: false,
            admin_runs: false,
            admin_runs_token: None,
            mcp_max_chars: None,
            ai: None,
            mcp_instructions: None,
            workers: None,
            queue: None,
            queue_timeout_s: None,
            max_connections: None,
            max_inflight_per_client: None,
            allowed_hosts: Vec::new(),
            drain_timeout_s: None,
            timeout_given: false,
            #[cfg(feature = "dev-server")]
            mcp_config: None,
        }
    }
}

impl Cli {
    /// Parses command-line arguments, excluding the program name.
    ///
    /// Long options accept both `--graph modern` and `--graph=modern`. A bare argument is taken
    /// as a script to evaluate, so `graphersal 'g.v().count().next()'` needs no flag at all.
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        // `--args-file FILE` / `@FILE` become ordinary arguments in front of the real ones.
        let args = crate::args_file::expand(args.into_iter().map(Into::into).collect())?;
        let mut cli = Cli::default();
        let mut server = false;
        let mut schema_path: Option<String> = None;
        let mut schema_mode: Option<SchemaMode> = None;
        // The first display option given: the playground UI sets those per run, so --server
        // rejects them instead of ignoring them.
        let mut display_flag: Option<String> = None;
        let mut mcp_config_path: Option<String> = None;
        let mut ui_profile_arg: Option<String> = None;
        let mut args = args.into_iter();

        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => {
                    (flag.to_string(), Some(value.to_string()))
                }
                _ => (arg.clone(), None),
            };

            // Reads the value of an option either from its `--flag=value` form or from the
            // following argument.
            let value = |args: &mut std::vec::IntoIter<String>| match inline.clone() {
                Some(value) => Ok(value),
                None => args
                    .next()
                    .ok_or_else(|| format!("Option {flag} requires a value")),
            };

            if matches!(
                flag.as_str(),
                "-f" | "--format" | "--max-rows" | "--max-items" | "--no-limit" | "--spelling"
            ) && display_flag.is_none()
            {
                display_flag = Some(flag.clone());
            }

            match flag.as_str() {
                "-h" | "--help" => {
                    return Ok(Cli {
                        mode: Mode::Help,
                        ..cli
                    });
                }
                "-V" | "--version" => {
                    return Ok(Cli {
                        mode: Mode::Version,
                        ..cli
                    });
                }
                "-i" | "--in" | "-" => {
                    cli.read_stdin = true;
                    cli.mode = Mode::Eval;
                }
                "--repl" => cli.repl = true,
                "-e" | "--eval" => {
                    cli.scripts.push(value(&mut args)?);
                    cli.mode = Mode::Eval;
                }
                "-g" | "--graph" => cli.graph = GraphSpec::parse(&value(&mut args)?),
                "--server" => server = true,
                "--schema" => schema_path = Some(value(&mut args)?),
                "--schema-mode" => {
                    let raw = value(&mut args)?;
                    schema_mode = Some(SchemaMode::from_name(&raw).ok_or_else(|| {
                        format!(
                            "Invalid --schema-mode value: {raw}. Expected none, open or closed \
                             (lowercase)"
                        )
                    })?);
                }
                "--create-store" => cli.create_store = true,
                "--read-only" => cli.read_only = true,
                "--layer" => cli.layer = true,
                "--layer-store" => cli.layer_store = Some(value(&mut args)?),
                "--on-damage" => {
                    let raw = value(&mut args)?;
                    cli.on_damage = Some(
                        graphersal::persist::DamagePolicy::parse(&raw)
                            .map_err(|why| format!("Invalid --on-damage value: {why}"))?,
                    );
                }
                "--port" => {
                    let raw = value(&mut args)?;
                    cli.port = raw.trim().parse::<u16>().map_err(|_| {
                        format!(
                            "Invalid --port value: {raw}. Expected a port number from 0 to 65535 \
                             (0 picks a free port)"
                        )
                    })?;
                }
                "--host" => cli.host = Some(value(&mut args)?),
                "--allowed-host" => cli.allowed_hosts.push(value(&mut args)?),
                "--ui-dir" => cli.ui_dir = Some(value(&mut args)?),
                "--ui-profile" => ui_profile_arg = Some(value(&mut args)?),
                "--mcp" => cli.mcp = true,
                "--mcp-read-only" => cli.mcp_read_only = true,
                "--mcp-query-tools" => cli.mcp_query_tools = true,
                "--admin-runs" => cli.admin_runs = true,
                "--admin-runs-token" => {
                    let token = value(&mut args)?;
                    if token.trim().is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
                        return Err(
                            "Invalid --admin-runs-token: use visible ASCII characters without \
                             spaces"
                                .to_string(),
                        );
                    }
                    cli.admin_runs_token = Some(token);
                }
                "--mcp-max-chars" => {
                    let raw = value(&mut args)?;
                    let n = raw
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n >= MCP_MIN_CHARS)
                        .ok_or_else(|| {
                            format!(
                                "Invalid --mcp-max-chars value: {raw}. Expected a number of \
                                 characters, at least {MCP_MIN_CHARS} (default 60000)"
                            )
                        })?;
                    cli.mcp_max_chars = Some(n);
                }
                "--ai" => cli.ai = Some(value(&mut args)?),
                "--mcp-config" => mcp_config_path = Some(value(&mut args)?),
                "--mcp-instructions" => {
                    cli.mcp_instructions = Some(read_mcp_instructions(&value(&mut args)?)?)
                }
                "--embedder" | "--default-embedder" => {
                    return Err(removed_embedder_flag(&flag));
                }
                "--mcp-token" => {
                    let token = value(&mut args)?;
                    if token.trim().is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
                        return Err(
                            "Invalid --mcp-token: use visible ASCII characters without spaces"
                                .to_string(),
                        );
                    }
                    cli.mcp_token = Some(token);
                }
                "-f" | "--format" => {
                    let name = value(&mut args)?;
                    cli.format = VisualizeFormat::from_name(&name).ok_or_else(|| {
                        format!(
                            "Unknown format: {name}. Available formats: {}",
                            VisualizeFormat::names().join(", ")
                        )
                    })?;
                }
                "-t" | "--timeout" => {
                    let raw = value(&mut args)?;
                    let ms = raw.trim().parse::<u64>().map_err(|_| {
                        format!(
                            "Invalid --timeout value: {raw}. Expected a non-negative integer \
                             number of milliseconds (0 disables the timeout)"
                        )
                    })?;
                    cli.timeout_ms = (ms > 0).then_some(ms);
                    cli.timeout_given = true;
                }
                "--workers" => cli.workers = Some(parse_positive("--workers", &value(&mut args)?)?),
                "--queue" => cli.queue = Some(parse_positive("--queue", &value(&mut args)?)?),
                "--queue-timeout" => {
                    cli.queue_timeout_s =
                        Some(parse_positive("--queue-timeout", &value(&mut args)?)? as u64)
                }
                "--max-connections" => {
                    cli.max_connections =
                        Some(parse_positive("--max-connections", &value(&mut args)?)?)
                }
                "--max-inflight-per-client" => {
                    cli.max_inflight_per_client = Some(parse_positive(
                        "--max-inflight-per-client",
                        &value(&mut args)?,
                    )?)
                }
                "--drain-timeout" => {
                    cli.drain_timeout_s = Some(parse_count("--drain-timeout", &value(&mut args)?)?)
                }
                "--max-rows" => cli.max_rows = Some(parse_limit("--max-rows", &value(&mut args)?)?),
                "--max-items" => {
                    cli.max_items = Some(parse_limit("--max-items", &value(&mut args)?)?)
                }
                "--no-limit" => cli.no_limit = true,
                "--spelling" => cli.spelling = parse_spelling(&value(&mut args)?)?,
                "--safe-limits" => cli.safe_limits = true,
                "--max-operations" => {
                    cli.max_operations = Some(parse_count("--max-operations", &value(&mut args)?)?)
                }
                "--max-string-size" => {
                    cli.max_string_size =
                        Some(parse_count("--max-string-size", &value(&mut args)?)?)
                }
                "--max-array-size" => {
                    cli.max_array_size = Some(parse_count("--max-array-size", &value(&mut args)?)?)
                }
                "--max-map-size" => {
                    cli.max_map_size = Some(parse_count("--max-map-size", &value(&mut args)?)?)
                }
                "--max-traversers" => {
                    cli.max_traversers = Some(parse_count("--max-traversers", &value(&mut args)?)?)
                }
                "--max-materialized-bytes" => {
                    cli.max_materialized_bytes =
                        Some(parse_count("--max-materialized-bytes", &value(&mut args)?)?)
                }
                "--max-value-depth" => {
                    cli.max_value_depth =
                        Some(parse_count("--max-value-depth", &value(&mut args)?)?)
                }
                "--memory-limit" => {
                    cli.memory_limit = Some(parse_memory_limit(&value(&mut args)?)?)
                }
                "--memory-headroom" => {
                    let raw = value(&mut args)?;
                    cli.memory_headroom = Some(raw.trim().parse::<u64>().map_err(|_| {
                        format!(
                            "Invalid --memory-headroom value: {raw}. Expected a non-negative \
                             integer number of bytes"
                        )
                    })?)
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return Err(format!("Unknown option: {other}"));
                }
                _ => {
                    cli.scripts.push(arg);
                    cli.mode = Mode::Eval;
                }
            }
        }

        if cli.repl && (cli.mode != Mode::Repl || server) {
            return Err(
                "--repl runs the interactive shell: drop --eval, --in, the script argument and \
                 --server"
                    .to_string(),
            );
        }
        if cli.on_damage.is_some() && !cli.create_store {
            return Err(
                "--on-damage is a creation parameter: use it with --create-store (or `graphersal \
                 store create <dir> --on-damage <policy>`)"
                    .to_string(),
            );
        }
        if cli.read_only && cli.create_store {
            return Err(
                "--read-only and --create-store exclude each other: a read-only open writes \
                 nothing, so it cannot create the store"
                    .to_string(),
            );
        }
        if let Some(layer_store) = &cli.layer_store {
            // A layer store keeps the base's identity and opens only over the same base, so
            // the base must be the same graph at every load: a Store or a packed snapshot.
            match &cli.graph {
                GraphSpec::Store(_) => {}
                GraphSpec::File(path) if GraphSource::is_snapshot_path(path) => {}
                other => {
                    let what = match other {
                        GraphSpec::File(path) => format!("the graph file {path}"),
                        _ => "a sample graph".to_string(),
                    };
                    return Err(crate::out::Note::new(format!(
                        "--layer-store needs a base with a lasting identity: {what} gets a new \
                         one at every load, so the layer store would never open over it again; \
                         make the base a Store (or a .gsnap) first"
                    ))
                    .command(
                        "make the base a Store",
                        "graphersal store create <base_dir> --from <graph>",
                    )
                    .command(
                        "then keep the layer over it",
                        format!(
                            "graphersal --graph <base_dir> --layer-store {layer_store} \
                             --create-store"
                        ),
                    )
                    .text());
                }
            }
            cli.layer = true;
        }
        if cli.layer && cli.create_store && cli.layer_store.is_none() {
            return Err(crate::out::Note::new(
                "--layer and --create-store exclude each other: a layer keeps its writes in \
                 memory and never writes its base, so it cannot create a store",
            )
            .command(
                "keep the layer durably in a new layer store over the base",
                "graphersal --graph <base> --layer-store <dir> --create-store",
            )
            .text());
        }
        if cli.layer && cli.read_only && cli.layer_store.is_none() {
            return Err(crate::out::Note::new(
                "--layer and --read-only exclude each other: the layer is where the writes \
                 go, and its base is never written (a Store base is opened read-only anyway)",
            )
            .command(
                "run a writable layer over the graph",
                "graphersal --graph <src> --layer",
            )
            .text());
        }
        // With --layer-store, --create-store creates the layer store, never the --graph.
        if cli.create_store && cli.layer_store.is_none() {
            match &cli.graph {
                GraphSpec::File(path) | GraphSpec::Store(path) => {
                    cli.graph = GraphSpec::Store(path.clone())
                }
                _ => {
                    return Err(
                        "--create-store needs --graph <dir>: the directory of the store to create"
                            .to_string(),
                    );
                }
            }
        }

        match schema_path {
            Some(path) => {
                match &cli.graph {
                    GraphSpec::Store(graph) => return Err(schema_refused(graph, "a Store")),
                    GraphSpec::File(graph) if GraphSource::is_snapshot_path(graph) => {
                        return Err(schema_refused(graph, "a packed snapshot"));
                    }
                    _ => {}
                }
                cli.schema = Some(SchemaSource {
                    path,
                    mode: schema_mode,
                });
            }
            None if schema_mode.is_some() => {
                return Err(
                    "--schema-mode needs --schema: it overrides the mode of the schema \
                            file"
                        .to_string(),
                );
            }
            None => {}
        }

        if server {
            if !cli.scripts.is_empty() || cli.read_stdin {
                return Err(
                    "--server serves the playground UI and evaluates no script: drop --eval, \
                     --in and the script argument (run the scripts in the UI instead)"
                        .to_string(),
                );
            }
            if let Some(flag) = display_flag {
                return Err(format!(
                    "{flag} does not apply to --server: the playground UI sets the display \
                     (format, row and item limits, spelling) per query. The limit options \
                     (--timeout, --memory-limit, --memory-headroom, --safe-limits, --max-operations, \
                     --max-traversers, ...) apply to every query of the server"
                ));
            }
            cli.mode = Mode::Server;
        } else if cli.host.is_some() {
            return Err(crate::out::Note::new(
                "--host needs --server: it is the address the dev server listens on",
            )
            .command(
                "serve the graph on every network address",
                "graphersal --graph <src> --server --host 0.0.0.0",
            )
            .text());
        } else if cli.mcp {
            return Err(crate::out::Note::new(
                "--mcp needs --server: the MCP endpoint is part of the dev server",
            )
            .command(
                "serve the graph with the MCP endpoint",
                "graphersal --graph <src> --server --mcp",
            )
            .text());
        }
        if cli.ai.is_some() {
            if !server {
                return Err(crate::out::Note::new(
                    "--ai needs --server: the AI Chat is part of the dev server",
                )
                .command(
                    "serve the graph with the AI Chat",
                    "graphersal --graph <src> --server --ai ai.json",
                )
                .text());
            }
            if !cfg!(feature = "ai") {
                return Err(
                    "--ai is not available: this graphersal was built without the `ai` feature"
                        .to_string(),
                );
            }
        }
        let pool_flag = [
            ("--workers", cli.workers.is_some()),
            ("--queue", cli.queue.is_some()),
            ("--queue-timeout", cli.queue_timeout_s.is_some()),
            (
                "--max-inflight-per-client",
                cli.max_inflight_per_client.is_some(),
            ),
            ("--drain-timeout", cli.drain_timeout_s.is_some()),
        ]
        .into_iter()
        .find_map(|(flag, given)| given.then_some(flag));
        if let Some(flag) = pool_flag
            && !(server && cli.read_only)
        {
            return Err(crate::out::Note::new(format!(
                "{flag} needs --server --read-only: it sets the worker pool of the read-only \
                 serving mode"
            ))
            .command(
                "serve the graph read-only with a pool of workers",
                format!("graphersal --graph <src> --read-only --server {flag} <N>"),
            )
            .text());
        }
        if cli.max_connections.is_some() && !server {
            return Err("--max-connections needs --server".to_string());
        }
        if cli.admin_runs_token.is_some() && !cli.admin_runs {
            return Err("--admin-runs-token needs --admin-runs".to_string());
        }
        if cli.admin_runs && !server {
            return Err(
                "--admin-runs needs --server: it lists and kills the dev server's runs".to_string(),
            );
        }
        if let Some(arg) = ui_profile_arg {
            if !server {
                return Err(
                    "--ui-profile needs --server: it chooses what the dev server's playground \
                     pages show"
                        .to_string(),
                );
            }
            cli.ui_profile = Some(read_ui_profile(&arg)?);
        }
        if !cli.allowed_hosts.is_empty() && !server {
            return Err(
                "--allowed-host needs --server: it names the dev server behind a reverse proxy"
                    .to_string(),
            );
        }
        if (cli.mcp_read_only
            || cli.mcp_token.is_some()
            || cli.mcp_query_tools
            || cli.mcp_instructions.is_some())
            && !cli.mcp
        {
            return Err(
                "--mcp-read-only, --mcp-token, --mcp-query-tools and --mcp-instructions need \
                 --mcp"
                    .to_string(),
            );
        }

        if cli.mcp_max_chars.is_some() && !cli.mcp {
            return Err("--mcp-max-chars needs --mcp".to_string());
        }

        if let Some(path) = mcp_config_path {
            if !cli.mcp {
                return Err("--mcp-config needs --mcp".to_string());
            }
            #[cfg(feature = "dev-server")]
            {
                cli.mcp_config = Some(read_mcp_config(
                    &path,
                    cli.mcp_instructions.clone(),
                    cli.mcp_query_tools,
                    cli.mcp_max_chars,
                    cli.mcp_read_only || cli.read_only,
                )?);
            }
            #[cfg(not(feature = "dev-server"))]
            {
                let _ = path;
                return Err(
                    "--mcp-config is not available: this graphersal was built without \
                            the `dev-server` feature"
                        .to_string(),
                );
            }
        }

        if cli.no_limit && (cli.max_rows.is_some() || cli.max_items.is_some()) {
            return Err(
                "--no-limit removes every display limit and cannot be combined with \
                        --max-rows or --max-items"
                    .to_string(),
            );
        }

        Ok(cli)
    }

    /// The display limits of this session: 100 rows and 100 nested items unless the command
    /// line says otherwise.
    pub fn render_options(&self) -> RenderOptions {
        if self.no_limit {
            return RenderOptions::unlimited().with_spelling(self.spelling);
        }
        RenderOptions::new()
            .with_max_rows(self.max_rows.unwrap_or(DEFAULT_MAX_ROWS))
            .with_max_items(self.max_items.unwrap_or(DEFAULT_MAX_ITEMS))
            .with_spelling(self.spelling)
    }
}

/// The longest `--mcp-instructions` text, in characters.
pub const MAX_MCP_INSTRUCTIONS_CHARS: usize = 20_000;

/// The smallest `--mcp-max-chars`: room for a status line, some results and the notes.
pub const MCP_MIN_CHARS: usize = 1000;

/// Reads the `--mcp-instructions` file: UTF-8, not empty, at most
/// [`MAX_MCP_INSTRUCTIONS_CHARS`] characters; returns the trimmed text.
fn read_mcp_instructions(path: &str) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("--mcp-instructions {path}: cannot read the file ({err})"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("--mcp-instructions {path}: the file is not UTF-8 text"))?;
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("--mcp-instructions {path}: the file is empty"));
    }
    let chars = text.chars().count();
    if chars > MAX_MCP_INSTRUCTIONS_CHARS {
        return Err(format!(
            "--mcp-instructions {path}: the text has {chars} characters, the limit is \
             {MAX_MCP_INSTRUCTIONS_CHARS}\nHelp: keep the operator notes short; the agent also \
             reads the schema and the saved queries of the graph itself"
        ));
    }
    Ok(text.to_string())
}

/// Reads and checks the `--mcp-config` file at `path` (JSON; an instructions `file` relative
/// to it), folds in the shorthand flags (the same setting in both is an error) and checks it
/// against the mode (`read_only`: a writing tool named in it is an error).
#[cfg(feature = "dev-server")]
pub fn read_mcp_config(
    path: &str,
    notes: Option<String>,
    query_tools: bool,
    max_chars: Option<usize>,
    read_only: bool,
) -> Result<graphersal_mcp::McpConfig, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("--mcp-config {path}: cannot read the file ({err})"))?;
    let base = std::path::Path::new(path)
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let mut read_file = |name: &str| -> Result<String, String> {
        let file = base.join(name);
        let bytes = std::fs::read(&file).map_err(|err| format!("cannot read the file ({err})"))?;
        String::from_utf8(bytes).map_err(|_| "the file is not UTF-8 text".to_string())
    };
    let config = graphersal_mcp::McpConfig::parse(&text, &mut read_file)
        .and_then(|config| config.with_flags(notes, query_tools, max_chars))
        .map_err(|err| format!("--mcp-config {path}: {err}"))?;
    config
        .check(read_only)
        .map_err(|err| format!("--mcp-config {path}: {err}"))?;
    Ok(config)
}

/// Whether a `--ui-profile` value is a profile name (lowercase letters, digits and `-`, starting
/// with a letter, at most 40 characters) rather than a file.
pub(crate) fn is_ui_profile_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    matches!(chars.next(), Some('a'..='z'))
        && raw.len() <= 40
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
}

/// Reads a `--ui-profile` value: a built-in profile's name (`full`, `demo`: the playground
/// checks the name and shows an unknown one as an error) becomes a JSON string; anything else
/// is a JSON file holding one profile object (checked in full by the playground, which shows an
/// invalid one as an error).
fn read_ui_profile(raw: &str) -> Result<serde_json::Value, String> {
    if is_ui_profile_name(raw) {
        return Ok(serde_json::Value::String(raw.to_string()));
    }
    let text = std::fs::read_to_string(raw).map_err(|err| {
        format!(
            "--ui-profile {raw}: cannot read the file ({err})\nHelp: --ui-profile takes a \
             built-in profile's name (full, demo) or a JSON file holding a profile object"
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|err| format!("--ui-profile {raw}: the file is not JSON ({err})"))?;
    if !value.is_object() {
        return Err(format!(
            "--ui-profile {raw}: the file must hold one JSON object (a profile: {{\"name\", \
             \"title\", \"startTab\", \"can\", \"tabs\", ...}})"
        ));
    }
    Ok(value)
}

/// Parses a `--spelling` / `/set spelling` value: `snake` or `camel`.
pub fn parse_spelling(raw: &str) -> Result<Spelling, String> {
    Spelling::parse(raw.trim()).ok_or_else(|| {
        format!(
            "Invalid spelling: {raw}. Expected \"snake\" (has_label()) or \"camel\" (hasLabel())"
        )
    })
}

/// Parses a resource-limit flag value: a non-negative integer, `0` meaning unlimited.
fn parse_count<T: std::str::FromStr>(flag: &str, raw: &str) -> Result<T, String> {
    raw.trim().parse::<T>().map_err(|_| {
        format!("Invalid {flag} value: {raw}. Expected a non-negative integer (0 means unlimited)")
    })
}

/// Parses the value of a count flag that must be at least 1 (`--workers`, `--queue`, ...).
fn parse_positive(flag: &str, raw: &str) -> Result<usize, String> {
    match raw.trim().parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "Invalid {flag} value: {raw}. Expected a positive integer"
        )),
    }
}

/// Parses a display limit flag value: an integer of at least 1.
fn parse_limit(flag: &str, raw: &str) -> Result<usize, String> {
    match raw.trim().parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "Invalid {flag} value: {raw}. Expected a positive integer; use --no-limit to show \
             results completely"
        )),
    }
}

impl Cli {
    /// Opens the `--graph` for a session: the layer store of `--layer-store` over it
    /// ([`GraphSpec::open_layer_store`]), a layer over it with `--layer`
    /// ([`GraphSpec::open_layer`]), else [`GraphSpec::open`] with the store and read-only flags.
    pub fn open_graph(&self) -> Result<Opened, StartError> {
        if let Some(layer_store) = &self.layer_store {
            return self.graph.open_layer_store(
                layer_store,
                self.create_store,
                self.on_damage,
                self.read_only,
            );
        }
        if self.layer {
            return self.graph.open_layer(self.schema.as_ref());
        }
        self.graph.open(
            self.create_store,
            self.on_damage,
            self.schema.as_ref(),
            self.read_only,
        )
    }

    /// Whether this is the read-only serving mode (`--server --read-only`): a pool of workers
    /// over the immutable graph, with safe default limits ([`Self::with_serving_defaults`]).
    pub fn read_only_serving(&self) -> bool {
        self.mode == Mode::Server && self.read_only
    }

    /// This command line with the safe defaults of the read-only serving mode: the SAFE script
    /// limits (each `--max-*` flag still overrides its own), `--timeout`
    /// [`SERVING_TIMEOUT_MS`] unless `--timeout` was given (`--timeout 0`: none) and
    /// `--max-materialized-bytes` [`SERVING_MAX_MATERIALIZED_BYTES`] unless given (`0`:
    /// unlimited).
    pub fn with_serving_defaults(&self) -> Self {
        let mut cli = self.clone();
        cli.safe_limits = true;
        if !cli.timeout_given {
            cli.timeout_ms = Some(SERVING_TIMEOUT_MS);
        }
        if cli.max_materialized_bytes.is_none() {
            cli.max_materialized_bytes = Some(SERVING_MAX_MATERIALIZED_BYTES);
        }
        cli
    }

    /// The script limits of this session. This is a trusted local front end, so the default is
    /// [`ScriptLimits::unlimited`]; `--safe-limits` switches to the SAFE defaults and every
    /// `--max-*` flag overrides its own field on top of either.
    pub fn script_limits(&self) -> ScriptLimits {
        let mut limits = if self.safe_limits {
            ScriptLimits::default()
        } else {
            ScriptLimits::unlimited()
        };
        if let Some(n) = self.max_operations {
            limits.max_operations = n;
        }
        if let Some(n) = self.max_string_size {
            limits.max_string_size = n;
        }
        if let Some(n) = self.max_array_size {
            limits.max_array_size = n;
        }
        if let Some(n) = self.max_map_size {
            limits.max_map_size = n;
        }
        if let Some(n) = self.max_value_depth {
            limits.max_value_depth = n;
        }
        limits
    }

    /// The traversal budget of the session: `--timeout`, `--max-traversers`,
    /// `--max-materialized-bytes` and `--max-value-depth`.
    pub fn budget(&self) -> ScriptBudget {
        ScriptBudget::new(self.timeout_ms)
            .with_max_traversers(self.traversal_max_traversers())
            .with_max_materialized_bytes(self.traversal_max_materialized_bytes())
            .with_max_value_depth(self.max_value_depth)
            .with_max_string_bytes(self.traversal_max_string_bytes())
    }

    /// Sets the process memory ceiling from `--memory-limit` and `--memory-headroom` (a flag
    /// not given keeps the library default). Called once, before any graph is opened: the
    /// ceiling is one setting of the whole process (every graph, every dev-server session).
    pub fn apply_memory_limit(&self) -> Result<(), String> {
        if let Some(limit) = self.memory_limit {
            graphersal::exec::set_memory_limit(limit).map_err(|err| err.to_string())?;
        }
        if self.memory_headroom.is_some() {
            graphersal::exec::set_memory_headroom(self.memory_headroom)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    /// The `traversal.max_string_bytes` default of the session, following the script's string
    /// limit: unlimited unless `--safe-limits` (then the engine default, 16 MiB, applies) or
    /// `--max-string-size` says otherwise (`0` is unlimited).
    pub fn traversal_max_string_bytes(&self) -> Option<i64> {
        match self.max_string_size {
            Some(0) => Some(i64::MAX),
            Some(n) => Some(i64::try_from(n).unwrap_or(i64::MAX)),
            None if self.safe_limits => None,
            None => Some(i64::MAX),
        }
    }

    /// The `traversal.max_materialized_bytes` default of the session from
    /// `--max-materialized-bytes` (`0` is unlimited); `None` (not given) keeps the engine
    /// default.
    pub fn traversal_max_materialized_bytes(&self) -> Option<i64> {
        match self.max_materialized_bytes? {
            0 => Some(i64::MAX),
            n => Some(i64::try_from(n).unwrap_or(i64::MAX)),
        }
    }

    /// The `traversal.max_traversers` default of the session: unlimited unless `--safe-limits`
    /// (then the engine default applies) or `--max-traversers` says otherwise (`0` is unlimited).
    pub fn traversal_max_traversers(&self) -> Option<i64> {
        match self.max_traversers {
            Some(0) => Some(i64::MAX),
            Some(n) => Some(i64::try_from(n).unwrap_or(i64::MAX)),
            None if self.safe_limits => None,
            None => Some(i64::MAX),
        }
    }
}

/// Renders a script evaluation failure as the text to show the user.
///
/// A traversal failure already carries a formatted diagnostic report, so it is returned verbatim
/// rather than nested in another error prefix; anything else is printed with its error chain.
pub fn format_eval_error(err: &rhai::EvalAltResult, limits: &ScriptLimits) -> String {
    if let Some(limit) = graphersal::script::resource_limit_from_rhai(err, limits) {
        return graphersal::error::format_diagnostic(&limit);
    }
    match err {
        rhai::EvalAltResult::ErrorRuntime(diagnostic, ..) if diagnostic.is_string() => {
            diagnostic.to_string()
        }
        // A script stopped by its time budget carries its diagnostic as the termination token.
        rhai::EvalAltResult::ErrorTerminated(diagnostic, ..) if diagnostic.is_string() => {
            diagnostic.to_string()
        }
        _ => {
            let mut buf = format!("Error: {err}");
            let mut current = std::error::Error::source(err);
            while let Some(source) = current {
                buf.push_str(&format!("\nCaused by: {source}"));
                current = source.source();
            }
            buf
        }
    }
}

/// Time budget of one script evaluation on a shared engine.
///
/// The traversals of a script enforce `evaluationTimeout` themselves. Rhai code between them,
/// such as a `loop {}`, is not a traversal, so the engine is also stopped from
/// [`Engine::on_progress`] once the script as a whole runs past the same budget.
#[derive(Clone, Debug, Default)]
pub struct ScriptBudget {
    limit: Option<Duration>,
    started: Arc<Mutex<Option<Instant>>>,
    max_traversers: Option<i64>,
    max_materialized_bytes: Option<i64>,
    max_value_depth: Option<i64>,
    max_string_bytes: Option<i64>,
}

impl ScriptBudget {
    /// A budget of `limit_ms` milliseconds per script; `None` never stops a script.
    pub fn new(limit_ms: Option<u64>) -> Self {
        Self {
            limit: limit_ms.map(Duration::from_millis),
            started: Arc::new(Mutex::new(None)),
            max_traversers: None,
            max_materialized_bytes: None,
            max_value_depth: None,
            max_string_bytes: None,
        }
    }

    /// Sets the session default of `traversal.max_traversers` (`None` keeps the engine default).
    pub fn with_max_traversers(mut self, max: Option<i64>) -> Self {
        self.max_traversers = max;
        self
    }

    /// Sets the session default of `traversal.max_materialized_bytes` (`None` keeps the engine
    /// default).
    pub fn with_max_materialized_bytes(mut self, max: Option<i64>) -> Self {
        self.max_materialized_bytes = max;
        self
    }

    /// Sets the session default of `traversal.max_string_bytes` (`None` keeps the engine
    /// default).
    pub fn with_max_string_bytes(mut self, max: Option<i64>) -> Self {
        self.max_string_bytes = max;
        self
    }

    /// Sets the session default of `traversal.max_value_depth` from `--max-value-depth` (`None`
    /// or `0` keeps the engine default).
    pub fn with_max_value_depth(mut self, max: Option<usize>) -> Self {
        self.max_value_depth = max
            .filter(|n| *n > 0)
            .map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        self
    }

    /// Default traversal options that carry the budget into every traversal source of a session:
    /// the scope's `g`, `_g` and `__` and the sources a script creates (`GraphSource::x()`).
    pub fn traversal_options(&self) -> Vec<(&'static str, ElementProperty)> {
        let mut options = Vec::new();
        if let Some(limit) = self.limit {
            options.push((
                "evaluationTimeout",
                ElementProperty::from(i64::try_from(limit.as_millis()).unwrap_or(i64::MAX)),
            ));
        }
        if let Some(max) = self.max_traversers {
            options.push(("traversal.max_traversers", ElementProperty::from(max)));
        }
        if let Some(max) = self.max_materialized_bytes {
            options.push((
                "traversal.max_materialized_bytes",
                ElementProperty::from(max),
            ));
        }
        if let Some(max) = self.max_value_depth {
            options.push(("traversal.max_value_depth", ElementProperty::from(max)));
        }
        if let Some(max) = self.max_string_bytes {
            options.push(("traversal.max_string_bytes", ElementProperty::from(max)));
        }
        options
    }

    /// Builds the engine of a session under `limits`, with the budget's options preset on the
    /// traversal sources a script creates itself and the budget installed.
    /// `graph` is the host graph of the global `embed(text)` (its database's models).
    pub fn engine(
        &self,
        limits: &ScriptLimits,
        graph: Arc<dyn graphersal::storage::AnyGraph>,
    ) -> Engine {
        let mut engine = graphersal::script::engine_with_options(
            limits,
            authorizer(),
            &self.traversal_options(),
        );
        graphersal::script::set_engine_graph(&mut engine, graph);
        self.install(&mut engine);
        engine
    }

    /// Builds the script scope over `graph` (with [`authorizer`]) with the budget as the default
    /// traversal timeout and
    /// `render` as the session display limits.
    pub fn scope(
        &self,
        graph: Arc<dyn graphersal::storage::AnyGraph>,
        render: &RenderOptions,
    ) -> Scope<'static> {
        let mut options = self.traversal_options();
        options.extend(graphersal::script::render_scope_options(render));
        graphersal::script::graph_scope_with_options(graph, &options, authorizer())
    }

    /// Replaces the traversal sources `g`, `_g` and `__` of a session scope by fresh ones carrying
    /// the budget's current options (after a REPL `/set` changed one); every other variable of
    /// the scope stays.
    pub fn refresh_scope(
        &self,
        scope: &mut Scope<'static>,
        graph: Arc<dyn graphersal::storage::AnyGraph>,
        render: &RenderOptions,
    ) {
        let fresh = self.scope(graph, render);
        for name in ["g", "_g", "__"] {
            if let Some(source) = fresh.get_value::<Dynamic>(name) {
                scope.set_or_push(name, source);
            }
        }
    }

    /// Stops `engine` once a script runs past the budget, checked every 1024 operations.
    pub fn install(&self, engine: &mut Engine) {
        let Some(limit) = self.limit else {
            return;
        };
        let started = self.started.clone();
        engine.on_progress(move |ops| {
            if ops & 1023 != 0 {
                return None;
            }
            let start = (*started.lock().ok()?)?;
            let elapsed = start.elapsed();
            (elapsed >= limit).then(|| Dynamic::from(script_timeout_diagnostic(limit, elapsed)))
        });
    }

    /// Starts the clock of the next script evaluation.
    pub fn start(&self) {
        if let Ok(mut started) = self.started.lock() {
            *started = Some(Instant::now());
        }
    }
}

/// Diagnostic of a script stopped by its budget outside of any traversal.
fn script_timeout_diagnostic(limit: Duration, elapsed: Duration) -> String {
    format!(
        "Error: Script exceeded evaluationTimeout of {} ms (ran {} ms)\n\
         Help: The script itself ran past the budget between traversals, for example in a loop.\n      \
         Bound the loop, or raise the budget with --timeout <ms>.",
        limit.as_millis(),
        elapsed.as_millis()
    )
}

/// Evaluates the scripts of a parsed command line and returns the process exit code.
///
/// Results go to `stdout`, one per script and only when the script produced a value; diagnostics
/// go to `stderr`. Evaluation stops at the first failing script.
pub fn run_eval(cli: &Cli) -> i32 {
    let mut scripts = cli.scripts.clone();

    if cli.read_stdin {
        let mut buf = String::new();
        if let Err(err) = io::stdin().read_to_string(&mut buf) {
            errln!("Error: cannot read script from stdin: {err}");
            return EXIT_USAGE_ERROR;
        }
        if !buf.trim().is_empty() {
            scripts.push(buf);
        }
    }

    if scripts.is_empty() {
        return EXIT_OK;
    }

    let opened = match cli.open_graph() {
        Ok(opened) => opened,
        Err(err) => {
            errln!("{}", err.message);
            return err.code;
        }
    };
    opened.close_on_signal(None, crate::signals::EXIT_INTERRUPTED);
    let code = eval_scripts(cli, scripts, opened.graph.clone());
    opened.close();
    code
}

/// Evaluates `scripts` against `graph`; returns the exit code.
fn eval_scripts(
    cli: &Cli,
    scripts: Vec<String>,
    graph: Arc<dyn graphersal::storage::AnyGraph>,
) -> i32 {
    let limits = cli.script_limits();
    let budget = cli.budget();
    let engine = budget.engine(&limits, graph.clone());
    let render = cli.render_options();
    let mut scope = budget.scope(graph, &render);

    for script in scripts {
        // Nobody reads the results any more (`graphersal -e .. | head -1`): stop quietly; the
        // caller's exit code says so (`out::EXIT_CLOSED_PIPE`).
        if !crate::out::stdout_open() {
            break;
        }
        budget.start();
        match engine.eval_with_scope::<Dynamic>(&mut scope, &script) {
            // A traversal left without a terminal executes while it is rendered; a failure there
            // is a failed script too (stderr, exit 1), not a result.
            Ok(value) => match graphersal::script::try_render_value(value, cli.format, &render) {
                Ok(rendered) => {
                    if !rendered.text.is_empty() {
                        outln!("{}", rendered.text);
                    }
                    // The notice is not part of the result: stdout stays clean for pipes.
                    if let Some(notice) = rendered.notice() {
                        errln!("{notice}");
                    }
                }
                Err(diagnostic) => {
                    errln!("{diagnostic}");
                    return EXIT_QUERY_ERROR;
                }
            },
            Err(err) => {
                let err = graphersal::script::map_eval_error(err, &limits);
                errln!("{}", format_eval_error(&err, &limits));
                return EXIT_QUERY_ERROR;
            }
        }
    }

    EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_dev_server_options() {
        let cli = Cli::parse([
            "--graph", "large", "--server", "--port", "0", "--ui-dir", "ui",
        ])
        .unwrap();
        assert_eq!(cli.mode, Mode::Server);
        assert_eq!(cli.port, 0);
        assert_eq!(cli.ui_dir.as_deref(), Some("ui"));
        assert_eq!(Cli::parse(["--server"]).unwrap().port, DEFAULT_PORT);
        assert!(Cli::parse(["--port", "70000"]).is_err());
        let err = Cli::parse(["--server", "-e", "1"]).unwrap_err();
        assert!(err.contains("--server"), "{err}");

        let cli = Cli::parse([
            "--server",
            "--mcp",
            "--mcp-read-only",
            "--mcp-token",
            "s3cret",
        ])
        .unwrap();
        assert!(cli.mcp && cli.mcp_read_only);
        assert_eq!(cli.mcp_token.as_deref(), Some("s3cret"));
        assert!(Cli::parse(["--mcp"]).unwrap_err().contains("--server"));
        assert!(
            Cli::parse(["--server", "--mcp-read-only"])
                .unwrap_err()
                .contains("--mcp")
        );
        assert!(Cli::parse(["--server", "--mcp", "--mcp-token", "a b"]).is_err());
        assert!(
            Cli::parse(["--ai", "ai.json"])
                .unwrap_err()
                .contains("--server")
        );
        assert!(Cli::parse(["--server", "--ai"]).is_err());
        if cfg!(feature = "ai") {
            let cli = Cli::parse(["--server", "--ai=ai.json"]).unwrap();
            assert_eq!(cli.ai.as_deref(), Some("ai.json"));
            assert!(!cli.mcp, "--ai does not need --mcp");
        }
        assert!(
            Cli::parse(["--server", "--mcp", "--mcp-query-tools"])
                .unwrap()
                .mcp_query_tools
        );
        assert!(
            Cli::parse(["--server", "--mcp-query-tools"])
                .unwrap_err()
                .contains("--mcp")
        );
    }

    #[test]
    fn parses_defaults() {
        let cli = Cli::parse(Vec::<String>::new()).unwrap();
        assert_eq!(cli.mode, Mode::Repl);
        assert_eq!(cli.graph, GraphSpec::Modern);
        assert!(!cli.read_stdin);
    }

    #[test]
    fn parses_the_schema_flags() {
        let cli = Cli::parse([
            "--graph",
            "g.graphml",
            "--schema=s.json",
            "--schema-mode",
            "closed",
        ])
        .unwrap();
        assert_eq!(
            cli.schema,
            Some(SchemaSource {
                path: "s.json".to_string(),
                mode: Some(SchemaMode::Closed),
            })
        );
        assert_eq!(
            Cli::parse(["--schema", "s.json"])
                .unwrap()
                .schema
                .unwrap()
                .mode,
            None
        );
        assert!(Cli::parse(["--schema-mode", "open"]).is_err());
        assert!(Cli::parse(["--schema", "s.json", "--schema-mode", "Open"]).is_err());
        assert!(Cli::parse(["--graph", "x.gsnap", "--schema", "s.json"]).is_err());
        assert!(Cli::parse(["--graph", "dir/", "--schema", "s.json"]).is_err());
    }

    #[test]
    fn parses_stdin_and_graph() {
        let cli = Cli::parse(["--in", "--graph", "modern"]).unwrap();
        assert_eq!(cli.mode, Mode::Eval);
        assert!(cli.read_stdin);
        assert_eq!(cli.graph, GraphSpec::Modern);
    }

    #[test]
    fn parses_inline_option_values() {
        let cli = Cli::parse(["--graph=./g.graphml", "--format=json"]).unwrap();
        assert_eq!(cli.graph, GraphSpec::File("./g.graphml".to_string()));
        assert_eq!(cli.format, VisualizeFormat::Json);
    }

    #[test]
    fn collects_scripts_in_order() {
        let cli = Cli::parse(["-e", "first", "second"]).unwrap();
        assert_eq!(cli.mode, Mode::Eval);
        assert_eq!(cli.scripts, vec!["first".to_string(), "second".to_string()]);
    }

    #[test]
    fn rejects_unknown_options_and_missing_values() {
        assert!(Cli::parse(["--nope"]).is_err());
        assert!(Cli::parse(["--graph"]).is_err());
    }

    #[test]
    fn parses_timeout() {
        assert_eq!(
            Cli::parse(["--timeout", "50"]).unwrap().timeout_ms,
            Some(50)
        );
        assert_eq!(Cli::parse(["--timeout=50"]).unwrap().timeout_ms, Some(50));
        assert_eq!(Cli::parse(["-t", "0"]).unwrap().timeout_ms, None);
        assert_eq!(Cli::parse(Vec::<String>::new()).unwrap().timeout_ms, None);
        assert!(Cli::parse(["--timeout", "-1"]).is_err());
        assert!(Cli::parse(["--timeout", "abc"]).is_err());
        assert!(Cli::parse(["--timeout"]).is_err());
    }

    #[test]
    fn parses_display_limits() {
        let cli = Cli::parse(Vec::<String>::new()).unwrap();
        assert_eq!(cli.render_options().max_rows, Some(DEFAULT_MAX_ROWS));
        assert_eq!(cli.render_options().max_items, Some(DEFAULT_MAX_ITEMS));
        let cli = Cli::parse(["--max-rows", "5", "--max-items=7"]).unwrap();
        assert_eq!(cli.render_options().max_rows, Some(5));
        assert_eq!(cli.render_options().max_items, Some(7));
        assert!(
            !Cli::parse(["--no-limit"])
                .unwrap()
                .render_options()
                .is_bounded()
        );
        assert!(Cli::parse(["--no-limit", "--max-rows", "5"]).is_err());
        assert!(Cli::parse(["--max-items", "3", "--no-limit"]).is_err());
        assert!(Cli::parse(["--max-rows", "0"]).is_err());
        assert!(Cli::parse(["--max-rows", "x"]).is_err());
    }

    #[test]
    fn rejects_unknown_formats() {
        assert!(Cli::parse(["--format", "yaml"]).is_err());
    }

    #[test]
    fn unknown_graph_names_are_file_paths() {
        assert_eq!(
            GraphSpec::parse("some_graph_from_disk.graphml"),
            GraphSpec::File("some_graph_from_disk.graphml".to_string())
        );
    }

    #[test]
    fn the_removed_embedder_flags_are_usage_errors() {
        for args in [
            vec!["--embedder", "a=minishlab/potion-base-8M"],
            vec!["--embedder=b=./models/x"],
            vec!["--default-embedder", "a"],
            vec!["--server", "--default-embedder=a"],
        ] {
            let err = Cli::parse(args.clone()).unwrap_err();
            assert!(err.contains("was removed in 0.5.0"), "{args:?}: {err}");
            assert!(
                err.contains("graphersal embed-model import <repo> --into <store>"),
                "{err}"
            );
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("graphersal-cli-args-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_args_file_is_merged_before_the_command_line() {
        let dir = scratch("merge");
        let file = dir.join("a.json");
        std::fs::write(
            &file,
            r#"{"_c": "comment", "graph": "empty", "server": true, "port": 8080,
                "mcp": true, "schema-mode": "open"}"#,
        )
        .unwrap();
        let path = file.to_str().unwrap();
        let cli = Cli::parse(["--args-file", path]).unwrap_err();
        assert!(cli.contains("--schema-mode needs --schema"), "{cli}");

        std::fs::write(
            &file,
            r#"{"graph": "empty", "server": true, "port": 8080, "mcp": true,
                "ui-dir": "ui"}"#,
        )
        .unwrap();
        let cli = Cli::parse([format!("@{path}"), "--port".into(), "0".into()]).unwrap();
        assert_eq!(cli.mode, Mode::Server);
        assert_eq!(cli.graph, GraphSpec::Empty);
        assert_eq!(cli.port, 0, "the command line wins");
        assert!(cli.mcp);
        assert_eq!(
            cli.ui_dir.as_deref(),
            Some(dir.join("ui").to_str().unwrap())
        );
        // A repeatable flag concatenates: the file's first, then the command line's.
        let repeat = dir.join("r.json");
        std::fs::write(&repeat, r#"{"eval": ["1", "2"]}"#).unwrap();
        let cli = Cli::parse([format!("@{}", repeat.display()), "-e".into(), "3".into()]).unwrap();
        assert_eq!(cli.scripts, ["1", "2", "3"]);

        // the existing validation runs on the merged list
        let err = Cli::parse([format!("--args-file={path}"), "-e".into(), "1".into()]).unwrap_err();
        assert!(err.contains("--server serves the playground UI"), "{err}");
        let err = Cli::parse(["--args-file", path, "--args-file", path]).unwrap_err();
        assert!(err.contains("only once"), "{err}");
        let err = Cli::parse(["--args-file", "/nonexistent/x.json"]).unwrap_err();
        assert!(err.contains("cannot read"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_example_args_file_parses() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let path = dir.join("args-dev-server.json");
        let cli = Cli::parse([
            "--args-file".to_string(),
            path.to_str().unwrap().to_string(),
        ])
        .unwrap();
        assert_eq!(cli.mode, Mode::Server);
        assert!(cli.mcp && cli.mcp_read_only);
        assert_eq!(cli.timeout_ms, Some(30000));
        assert!(
            cli.mcp_instructions
                .as_deref()
                .is_some_and(|text| text.contains("TinkerPop"))
        );
    }

    #[test]
    fn mcp_instructions_are_checked() {
        let dir = scratch("notes");
        let notes = dir.join("n.md");
        let path = notes.to_str().unwrap();
        std::fs::write(&notes, "  Be kind.\n").unwrap();
        let cli = Cli::parse(["--server", "--mcp", "--mcp-instructions", path]).unwrap();
        assert_eq!(cli.mcp_instructions.as_deref(), Some("Be kind."));
        let err = Cli::parse(["--server", "--mcp-instructions", path]).unwrap_err();
        assert!(err.contains("need --mcp"), "{err}");
        std::fs::write(&notes, "  \n").unwrap();
        assert!(
            Cli::parse(["--server", "--mcp", "--mcp-instructions", path])
                .unwrap_err()
                .contains("empty")
        );
        std::fs::write(&notes, [0xff, 0xfe]).unwrap();
        assert!(
            Cli::parse(["--server", "--mcp", "--mcp-instructions", path])
                .unwrap_err()
                .contains("UTF-8")
        );
        std::fs::write(&notes, "x".repeat(MAX_MCP_INSTRUCTIONS_CHARS)).unwrap();
        assert!(Cli::parse(["--server", "--mcp", "--mcp-instructions", path]).is_ok());
        std::fs::write(&notes, "x".repeat(MAX_MCP_INSTRUCTIONS_CHARS + 1)).unwrap();
        let err = Cli::parse(["--server", "--mcp", "--mcp-instructions", path]).unwrap_err();
        assert!(
            err.contains("--mcp-instructions") && err.contains("limit"),
            "{err}"
        );
        let missing =
            Cli::parse(["--server", "--mcp", "--mcp-instructions", "/nonexistent/n"]).unwrap_err();
        assert!(missing.contains("cannot read"), "{missing}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "dev-server")]
    #[test]
    fn ui_profile_takes_a_name_or_a_json_file_and_needs_server() {
        let cli = Cli::parse(["--server", "--ui-profile", "demo"]).unwrap();
        assert_eq!(cli.ui_profile, Some(serde_json::json!("demo")));
        // An unknown name passes: the playground shows it as an error.
        let cli = Cli::parse(["--server", "--ui-profile", "nope-2"]).unwrap();
        assert_eq!(cli.ui_profile, Some(serde_json::json!("nope-2")));
        assert!(Cli::parse(["--server"]).unwrap().ui_profile.is_none());
        let err = Cli::parse(["--ui-profile", "demo"]).unwrap_err();
        assert!(err.contains("--ui-profile needs --server"), "{err}");

        let dir =
            std::env::temp_dir().join(format!("graphersal-ui-profile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("profile.json");
        std::fs::write(
            &file,
            r#"{"name": "mine", "title": "Mine", "startTab": "play"}"#,
        )
        .unwrap();
        let path = file.to_str().unwrap();
        let cli = Cli::parse(["--server", "--ui-profile", path]).unwrap();
        assert_eq!(cli.ui_profile.unwrap()["name"], "mine");
        std::fs::write(&file, "[1]").unwrap();
        let err = Cli::parse(["--server", "--ui-profile", path]).unwrap_err();
        assert!(err.contains("must hold one JSON object"), "{err}");
        std::fs::write(&file, "{").unwrap();
        let err = Cli::parse(["--server", "--ui-profile", path]).unwrap_err();
        assert!(err.contains("is not JSON"), "{err}");
        let missing = dir.join("missing.json");
        let err = Cli::parse(["--server", "--ui-profile", missing.to_str().unwrap()]).unwrap_err();
        assert!(err.contains("cannot read the file"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(feature = "dev-server")]
    fn mcp_config_is_read_and_checked_while_parsing() {
        let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        // Both examples parse; the knowledge-graph one on a read-only server.
        let kb = examples.join("mcp-kb-readonly.json");
        let kb = kb.to_str().unwrap();
        let cli = Cli::parse(["--server", "--read-only", "--mcp", "--mcp-config", kb]).unwrap();
        let config = cli.mcp_config.expect("read");
        assert_eq!(config.answer_limit_chars(), Some(30000));
        // A relative instructions file resolves against the configuration's directory.
        let short = examples.join("mcp-short.json");
        let short = short.to_str().unwrap();
        let cli = Cli::parse(["--server", "--mcp", "--mcp-config", short]).unwrap();
        assert!(cli.mcp_config.expect("read").has_saved_query_tools());
        // The flag of the same setting is an error, so is a missing --mcp.
        let err = Cli::parse([
            "--server",
            "--mcp",
            "--mcp-query-tools",
            "--mcp-config",
            short,
        ])
        .unwrap_err();
        assert!(
            err.contains("--mcp-query-tools") && err.contains("saved_query_tools"),
            "{err}"
        );
        let err = Cli::parse(["--server", "--mcp-config", short]).unwrap_err();
        assert!(err.contains("--mcp-config needs --mcp"), "{err}");

        let dir = scratch("mcp-config");
        let file = dir.join("c.json");
        let path = file.to_str().unwrap();
        std::fs::write(&file, r#"{"tools": {"include": ["gql", "set_schema"]}}"#).unwrap();
        assert!(Cli::parse(["--server", "--mcp", "--mcp-config", path]).is_ok());
        let err =
            Cli::parse(["--server", "--mcp", "--mcp-read-only", "--mcp-config", path]).unwrap_err();
        assert!(err.contains(path) && err.contains("set_schema"), "{err}");
        std::fs::write(&file, r#"{"descripton": "short"}"#).unwrap();
        let err = Cli::parse(["--server", "--mcp", "--mcp-config", path]).unwrap_err();
        assert!(err.contains("did you mean \"descriptions\""), "{err}");
        // The args file takes it as a path relative to itself.
        let args = dir.join("args.json");
        std::fs::write(&file, r#"{"descriptions": "short"}"#).unwrap();
        std::fs::write(
            &args,
            r#"{"server": true, "mcp": true, "mcp-config": "c.json"}"#,
        )
        .unwrap();
        let cli = Cli::parse(["--args-file", args.to_str().unwrap()]).unwrap();
        assert!(cli.mcp_config.is_some());
        let missing =
            Cli::parse(["--server", "--mcp", "--mcp-config", "/nonexistent/c.json"]).unwrap_err();
        assert!(missing.contains("cannot read"), "{missing}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
