//! The client path of the HTTP API: `POST /api/v1/gql` ([`Session::run_gql_text`]), a saved
//! query of any language called through `POST /api/v1/query` ([`Session::run_saved_query_text`])
//! and a Gremlin text with parameters, `POST /api/v1/gremlin` ([`Session::run_gremlin_text`]),
//! run without any Rhai call text and without the playground's response.
//!
//! The JSON parameters become engine values directly ([`json_params`], typed exactly as the call
//! text `g.gql("..", #{..})` / `g.query("..", #{..})` types them through Rhai literals); the
//! query runs as the call in a script would ([`ScriptGraphTraversalSource::gql_from_host`],
//! [`ScriptGraphTraversalSource::query_from_host`] on the session source `g` of
//! [`ScriptGraphTraversalSource::host_source`], with the session's presets, authorizer, script
//! limits and `now()`); a Gremlin text runs in the scope of that `g` with each parameter bound as
//! a script variable (and all as `params`), its compiled form taken from the thread's cache of
//! compiled scripts ([`ScriptGraphTraversalSource::eval_from_host`]). Each is ONE run like
//! [`Session::execute_with_cancel`]: the same whole-run
//! unit, commit and rollback, cancellation, workload channel and automatic checkpoint. A saved
//! query's definition is read once, by the call itself. The answer is an [`ApiAnswer`] (the
//! envelope of [`crate::envelope`]): `200` with `{results, columns?, mutated, changes, counters,
//! commit_seq, run_id?, profile?}`, written as JSON text once, or the failure's problem document
//! with its status (the partial `profile` as an extension when asked). The rows of a
//! returned traversal are written straight from the execution's values (the engine's value codec), a value a
//! Rhai body computed straight from the script value
//! ([`graphersal::script::write_script_results_json_with`]), with no display, no graph info, no
//! subgraph and no copy of the results. Results are written in the typed value encoding
//! ([`graphersal::script::ValueEncoding::Typed`]: `g:Vertex`, `g:Edge`, `g:Path` with its
//! labels, `g:UUID`, temporal tags, `g:Int64` beyond 2^53 - 1, ...), and parameters are read in
//! it ([`json_params`]).

use std::sync::Arc;

use graphersal::auth::Authorizer;
use graphersal::changes::RollbackReason;
use graphersal::error::ErrorCode;
use graphersal::exec::{CancelToken, RenderOptions};
use graphersal::prelude::*;
use graphersal::profile::TraversalMetrics;
use graphersal::script::rhai::{Dynamic, EvalAltResult};
use graphersal::script::{
    RenderedText, ScriptExecution, ScriptGraphTraversalSource, TypedValue, ValueEncoding,
    render_scope_options, schema_of_value, write_script_results_json_with,
};
use graphersal::storage::{AnyGraph, MutationCounts};
use serde::Deserialize;
use serde_json::Value;

use crate::envelope::{ApiAnswer, QueryOptions};
use crate::error::SessionError;
use crate::problem::{Problem, ProblemCode, codes};
use crate::session::{CANCELLED_DIAGNOSTIC, RunUnitGuard, error_of_diagnostic, script_error};
use crate::{RunOptions, Session};

/// How deep the parameters of a call may nest: the bound of the call text's Rhai literals
/// ([`crate::queries::gql_call_text`]), so both paths refuse the same requests.
const MAX_PARAM_DEPTH: usize = 128;

/// Where a call of the client path runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    /// The session that writes (a host's one session thread): every call, in a whole-run unit.
    Session,
    /// A reader beside it (a host's pool of reader sessions over the same graph): only a call
    /// that reads, decided before anything runs (a GQL plan that writes nothing, a saved query
    /// written in GQL that reads only); no whole-run unit (it would hold the graph's lock
    /// upgradable, one thread at a time), no commit position read (a write of another thread
    /// is not this call's), never an automatic checkpoint. Any other call answers `None`:
    /// nothing ran, the host runs it on the session.
    Reader,
}

/// A call of the client path.
pub(crate) enum ClientCall<'a> {
    /// `g.gql(query, params)`.
    Gql {
        query: &'a str,
        params: Vec<(CompactString, ElementProperty)>,
    },
    /// `g.query(name, args)` of a saved query in any language.
    Saved {
        name: &'a str,
        args: Vec<(CompactString, ElementProperty)>,
    },
    /// A script text (Gremlin in Rhai) with its named parameters bound as script variables.
    Script {
        text: &'a str,
        params: Vec<(CompactString, ElementProperty)>,
    },
}

/// The parameters of a call as engine values: `params` a JSON object (parameter name ->
/// value; `null` for none), read in the typed API encoding
/// ([`graphersal::script::ValueEncoding::Typed`]). Plain JSON is typed exactly as the call
/// text types it through Rhai literals ([`crate::queries::gql_call_text`]): `null` -> null, a
/// boolean, an integer -> an integer (one beyond the `i64` range is refused, never turned into a
/// float), any other number -> a float, a string -> a string (never sniffed for a date, uuid,
/// ...), an array -> a list, an object -> a map with its keys in name order. An object with a
/// `"@type"` key is a tagged value, read by [`TypedValue`] (`g:Int64`, `g:Double`, `g:UUID`,
/// the temporal tags, `graphersal:Vector`, `g:Map`, `graphersal:Object`; a vertex, an edge, a
/// path or an unknown tag is refused). `what` names the parameters in the error of a
/// non-object, which reads like the call text's.
pub(crate) fn json_params(
    params: &Value,
    what: &str,
) -> Result<Vec<(CompactString, ElementProperty)>, SessionError> {
    match params {
        Value::Null => Ok(Vec::new()),
        Value::Object(map) => map
            .iter()
            .map(|(name, value)| Ok((CompactString::new(name), json_value(value, 1)?)))
            .collect(),
        other => Err(SessionError::coded(
            ErrorCode::INVALID_PARAMETER,
            format!(
                "{what} are a JSON object (parameter name -> value), not {}",
                match other {
                    Value::Array(_) => "an array",
                    Value::String(_) => "a string",
                    Value::Number(_) => "a number",
                    _ => "a boolean",
                }
            ),
        )),
    }
}

/// One parameter value at nesting `depth` (the parameters' object is 0).
fn json_value(value: &Value, depth: usize) -> Result<ElementProperty, SessionError> {
    if depth > MAX_PARAM_DEPTH {
        return Err(SessionError::coded(
            ErrorCode::INVALID_PARAMETER,
            format!("the arguments nest deeper than {MAX_PARAM_DEPTH} levels"),
        ));
    }
    Ok(match value {
        Value::Null => ElementProperty::Null,
        Value::Bool(b) => ElementProperty::Boolean(*b),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(int), _, _) => ElementProperty::from(int),
            (None, Some(_), _) => {
                return Err(SessionError::coded(
                    ErrorCode::INVALID_PARAMETER,
                    wide_integer(&n.to_string()),
                ));
            }
            (None, None, Some(float)) if float.is_finite() => ElementProperty::from(float),
            _ => {
                return Err(SessionError::coded(
                    ErrorCode::INVALID_PARAMETER,
                    format!("the number {n} has no Rhai literal"),
                ));
            }
        },
        Value::String(text) => ElementProperty::String(CompactString::new(text)),
        Value::Array(items) => ElementProperty::Array(
            items
                .iter()
                .map(|item| json_value(item, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        // A tagged value of the typed encoding (or a malformed one: refused, never a map).
        Value::Object(map) if map.contains_key("@type") => TypedValue::deserialize(value)
            .map_err(|err| {
                SessionError::coded(
                    ErrorCode::INVALID_PARAMETER,
                    format!("a parameter value is not a typed value: {err}"),
                )
            })?
            .into_value(),
        Value::Object(map) => {
            // A script's map holds its keys in name order.
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if !entries.is_sorted_by(|a, b| a.0 <= b.0) {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            ElementProperty::Object(Box::new(
                entries
                    .into_iter()
                    .map(|(key, item)| Ok((CompactString::new(key), json_value(item, depth + 1)?)))
                    .collect::<Result<PropertyMap, SessionError>>()?,
            ))
        }
    })
}

/// The refusal of an integer literal beyond the `i64` range.
fn wide_integer(literal: &str) -> String {
    format!(
        "the integer {literal} is outside the int64 range (-9223372036854775808 to \
         9223372036854775807): an integer is never turned into a float; send a float with a \
         fraction or an exponent, or a string"
    )
}

/// Refuses a JSON text holding an integer literal (no fraction, no exponent) beyond the `i64`
/// range anywhere outside a string: a JSON parser without arbitrary precision reads such a
/// literal as a float, so the typed encoding's rule "an integer is never turned into a float"
/// ([`graphersal::script::TypedValue`]) is checked on the text, before it is parsed. A host
/// calls it on the request body of a public query endpoint (`POST /api/v1/gql`, `/gremlin`,
/// `/query`) and the WebAssembly engine on its arguments. Linear, no allocation; a malformed
/// text is left to the parser.
pub fn check_integer_literals(text: &str) -> Result<(), SessionError> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                // Skip the string, escapes included.
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                i += 1;
                let mut integer = true;
                while i < bytes.len()
                    && matches!(bytes[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
                {
                    integer &= bytes[i].is_ascii_digit();
                    i += 1;
                }
                let literal = &text[start..i];
                if integer && literal.parse::<i64>().is_err() && literal != "-" {
                    return Err(SessionError::coded(
                        ErrorCode::INVALID_PARAMETER,
                        wide_integer(literal),
                    ));
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

/// `{"data": .., "schema": .., "definitions": ..}` of an answer.
#[derive(Default, Clone, Copy)]
struct Changes {
    data: bool,
    schema: bool,
    definitions: bool,
}

impl Changes {
    fn write(self, out: &mut String) {
        let flag = |b: bool| if b { "true" } else { "false" };
        out.push_str("{\"data\":");
        out.push_str(flag(self.data));
        out.push_str(",\"schema\":");
        out.push_str(flag(self.schema));
        out.push_str(",\"definitions\":");
        out.push_str(flag(self.definitions));
        out.push('}');
    }

    fn to_value(self) -> Value {
        serde_json::json!({"data": self.data, "schema": self.schema,
                           "definitions": self.definitions})
    }
}

/// `{"vertices_created": .., ...}` of an answer: the committed unit's mutation counts
/// ([`MutationCounts`]), `null` when they are not known (the storage does not count, a failed
/// run, a run without a whole-run unit that changed the graph).
fn write_counters(counters: Option<MutationCounts>, out: &mut String) {
    use std::fmt::Write as _;
    let Some(c) = counters else {
        out.push_str("null");
        return;
    };
    // Writing into a `String` cannot fail.
    let _ = write!(
        out,
        "{{\"vertices_created\":{},\"vertices_deleted\":{},\"edges_created\":{},\
         \"edges_deleted\":{},\"properties_set\":{},\"labels_changed\":{}}}",
        c.vertices_created,
        c.vertices_deleted,
        c.edges_created,
        c.edges_deleted,
        c.properties_set,
        c.labels_changed
    );
}

/// What the run committed, for the answer's envelope: `mutated`, `changes`, `counters`,
/// `commit_seq`.
#[derive(Default, Clone, Copy)]
struct Committed {
    /// The commit position moved (`mutated`).
    mutated: bool,
    changes: Changes,
    /// `None`: not known (`null`).
    counters: Option<MutationCounts>,
    /// The commit sequence number after a committed write; `None` otherwise (`null`).
    commit_seq: Option<u64>,
}

/// What the call answered before the run closed its unit.
enum Outcome {
    /// `body` holds `{"results":[..]` (the rows written once); the profile's JSON.
    Ok {
        body: String,
        profile: Option<String>,
        /// The `RETURN` column names of a GQL query ([`ScriptExecution::columns`]); `None` for
        /// any other run (no `columns` in the answer).
        columns: Option<Vec<String>>,
    },
    /// The failure and the (partial) profile's JSON.
    Failed {
        problem: Box<Problem>,
        profile: Option<String>,
    },
}

impl Outcome {
    /// The failure of an error map (`{message, code, help?, step_id?, step_path?, position?,
    /// diagnostic}`: an execution's, a script's).
    fn failed(error: &Value) -> Self {
        Outcome::Failed {
            problem: Box::new(problem_of_error(error)),
            profile: None,
        }
    }

    /// The `RETURN` column names of a GQL query's outcome, `None` for any other run or a failure.
    #[cfg(test)]
    fn columns(&self) -> Option<&[String]> {
        match self {
            Outcome::Ok { columns, .. } => columns.as_deref(),
            Outcome::Failed { .. } => None,
        }
    }

    fn failed_with(diagnostic: &str, code: ErrorCode) -> Self {
        Self::failed(&error_of_diagnostic(diagnostic, code))
    }

    /// The outcome of `count` results under `limit` (`options.limit`): `None` within it, else
    /// the failure `6005` (with the run's `profile`).
    fn too_many(count: usize, limit: Option<u64>, profile: Option<String>) -> Option<Self> {
        let limit = limit?;
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        (count > limit).then(|| Outcome::Failed {
            problem: Box::new(
                Problem::new(
                    codes::RESULT_TOO_LARGE,
                    format!("the run answered {count} results, more than options.limit ({limit})"),
                )
                .with_help(
                    "Narrow the query (a filter, `LIMIT n` in GQL, `.limit(n)` in Gremlin) or \
                     raise options.limit; nothing of the run was kept (a write was rolled back).",
                )
                .with_detail_field("limit", Value::from(limit))
                .with_detail_field("count", Value::from(count)),
            ),
            profile,
        })
    }
}

/// The problem of an error map (`Outcome::failed`): its code (else `3000` operation_failed),
/// `message` as `detail`, `help`, and the failing step (`step_id`, `step_path`) and the script
/// position (`position`) as `details`.
fn problem_of_error(error: &Value) -> Problem {
    let code = error
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|code| u16::try_from(code).ok())
        .map(|code| ProblemCode::of_engine(ErrorCode::new(code)))
        .unwrap_or(codes::OPERATION_FAILED);
    let detail = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(code.title());
    let mut problem = Problem::new(code, detail);
    if let Some(help) = error.get("help").and_then(Value::as_str) {
        problem = problem.with_help(help);
    }
    for key in ["step_id", "step_path", "position"] {
        if let Some(value) = error.get(key) {
            problem = problem.with_detail_field(key, value.clone());
        }
    }
    problem
}

/// The answer: the envelope around the outcome. `profile`: whether the answer carries one
/// (`options.profile`).
fn answer_of(out: Outcome, committed: Committed, profile: bool) -> ApiAnswer {
    match out {
        Outcome::Ok {
            body: mut text,
            profile: profile_json,
            columns,
        } => {
            if let Some(columns) = columns {
                text.push_str(",\"columns\":");
                text.push_str(&Value::from(columns).to_string());
            }
            text.push_str(",\"mutated\":");
            text.push_str(if committed.mutated { "true" } else { "false" });
            text.push_str(",\"changes\":");
            committed.changes.write(&mut text);
            text.push_str(",\"counters\":");
            write_counters(committed.counters, &mut text);
            text.push_str(",\"commit_seq\":");
            match committed.commit_seq {
                Some(seq) => text.push_str(&seq.to_string()),
                None => text.push_str("null"),
            }
            let profile = profile.then(|| profile_json.unwrap_or_else(|| "null".to_string()));
            ApiAnswer::ok(text, profile)
        }
        Outcome::Failed {
            problem,
            profile: profile_json,
        } => {
            let mut problem = *problem;
            // Rare: a run without a whole-run unit (`read_only_runs`) that committed before it
            // failed, or a commit whose position could not be read after it: what it kept.
            if committed.mutated {
                problem = problem
                    .with_extension("mutated", Value::Bool(true))
                    .with_extension("changes", committed.changes.to_value())
                    .with_extension(
                        "commit_seq",
                        committed.commit_seq.map_or(Value::Null, Value::from),
                    );
            }
            if profile {
                let partial = profile_json
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or(Value::Null);
                problem = problem.with_extension("profile", partial);
            }
            ApiAnswer::failed(problem)
        }
    }
}

/// The render options of a query run: one row and item displayed (nothing here renders), the
/// spelling of the profile and the errors.
fn render_of(options: &QueryOptions) -> RenderOptions {
    RenderOptions::new()
        .with_max_rows(1)
        .with_max_items(1)
        .with_spelling(options.spelling)
}

/// The playground's run options of a query run (for the classification of a value only the
/// playground knows, `Session::classify`).
fn run_options_of(options: &QueryOptions) -> RunOptions {
    RunOptions {
        profile: options.profile,
        profile_types: options.profile_types.clone(),
        max_rows: Some(1),
        max_items: Some(1),
        spelling: options.spelling,
        ..RunOptions::default()
    }
}

/// The smaller of a request's budget and a preset's (`None`: no preset).
fn capped(request: u64, preset: Option<u64>) -> u64 {
    preset.map_or(request, |preset| request.min(preset))
}

impl Session {
    /// One run of `call` on the client path (module docs), stopped by `cancel`, answered as
    /// an [`ApiAnswer`]; `failed` names a failure the engine answers no error object for.
    pub(crate) fn run_client(
        &mut self,
        call: ClientCall<'_>,
        options: &QueryOptions,
        authorizer: Arc<dyn Authorizer>,
        cancel: &CancelToken,
        failed: impl FnOnce() -> String,
    ) -> ApiAnswer {
        let profile = options.profile;
        match self.run_client_on(Lane::Session, call, options, authorizer, cancel, failed) {
            Some(answer) => answer,
            // Not reached: only a reader hands a call back.
            None => answer_of(
                Outcome::failed_with("the call was not run", ErrorCode::INTERNAL_ERROR),
                Committed::default(),
                profile,
            ),
        }
    }

    /// [`Self::run_client`] on `lane`: `None` only on [`Lane::Reader`], for a call that may
    /// write (nothing ran).
    pub(crate) fn run_client_on(
        &mut self,
        lane: Lane,
        call: ClientCall<'_>,
        options: &QueryOptions,
        authorizer: Arc<dyn Authorizer>,
        cancel: &CancelToken,
        failed: impl FnOnce() -> String,
    ) -> Option<ApiAnswer> {
        // A reader never runs a script text: whether it writes is not decided here.
        if lane == Lane::Reader && matches!(call, ClientCall::Script { .. }) {
            return None;
        }
        // Like `execute_with_cancel`: a call cancelled while it waited runs nothing.
        if cancel.is_cancelled() {
            return Some(answer_of(
                Outcome::failed_with(CANCELLED_DIAGNOSTIC, ErrorCode::CANCELLED),
                Committed::default(),
                options.profile,
            ));
        }
        let previous = std::mem::replace(
            &mut *self
                .run_cancel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            cancel.clone(),
        );
        let answer =
            graphersal::workload::scope(graphersal::workload::current_channel(), false, || {
                cancel.scope(|| self.client_in_scope(lane, call, options, authorizer, failed))
            });
        *self
            .run_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = previous;
        // The next run has the presets' script budget unless it sets its own.
        self.run_budget
            .store(0, std::sync::atomic::Ordering::Relaxed);
        if lane == Lane::Session {
            self.run_due_checkpoint();
        }
        answer
    }

    fn client_in_scope(
        &mut self,
        lane: Lane,
        call: ClientCall<'_>,
        options: &QueryOptions,
        authorizer: Arc<dyn Authorizer>,
        failed: impl FnOnce() -> String,
    ) -> Option<ApiAnswer> {
        let started = web_time::Instant::now();
        *self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(started);
        // `options.timeout_ms`: the script budget of this run, never above the presets' (`0`:
        // the presets').
        let budget = options
            .timeout_ms
            .map_or(0, |ms| capped(ms, self.presets().script_timeout_ms));
        self.run_budget
            .store(budget, std::sync::atomic::Ordering::Relaxed);
        // The options of an API run's scope: one row and item displayed, which nothing here
        // renders; the spelling of the profile and the errors.
        let render = render_of(options);
        let any: Arc<dyn AnyGraph> = self.graph.clone();
        // The served graph's embedding models are those of `embed(text)` too.
        graphersal::script::set_engine_graph(&mut self.engine, any.clone());
        let mut scope_options = self.presets().option_slice();
        // `options.timeout_ms`: the traversals' `evaluationTimeout`, never above the preset's.
        if let Some(ms) = options.timeout_ms {
            let preset = scope_options
                .iter()
                .find(|(key, _)| *key == "evaluationTimeout")
                .and_then(|(_, value)| value.as_i64())
                .and_then(|ms| u64::try_from(ms).ok())
                .filter(|ms| *ms > 0);
            let ms = i64::try_from(capped(ms, preset)).unwrap_or(i64::MAX);
            scope_options.retain(|(key, _)| *key != "evaluationTimeout");
            scope_options.push(("evaluationTimeout", ElementProperty::from(ms)));
        }
        scope_options.extend(render_scope_options(&render));
        let g = ScriptGraphTraversalSource::host_source(
            any,
            &scope_options,
            authorizer,
            self.presets().ceilings,
        );
        drop(scope_options);
        let refused = |err: GraphError| {
            let code = err.code();
            let diagnostic = format_diagnostic(&TraverserError::from(err));
            Some(answer_of(
                Outcome::failed_with(&diagnostic, code),
                Committed::default(),
                options.profile,
            ))
        };
        let session = lane == Lane::Session;
        // Read before the run: a graph that cannot be read runs nothing. A reader reads no
        // position: another thread's write would move it.
        let seq_before = match session {
            false => 0,
            true => match self.graph.last_commit_seq() {
                Ok(seq) => seq,
                Err(err) => return refused(err),
            },
        };
        // The whole run is one unit, as for `execute_in_scope` (never on a reader).
        let mark = if self.read_only_runs || !session {
            None
        } else {
            match self.graph.begin_run() {
                Ok(mark) => Some(mark),
                Err(err) => return refused(err),
            }
        };
        let unwind_guard = RunUnitGuard {
            graph: self.graph.clone(),
            mark,
        };
        // The source ends with the call (a script's scope takes it as `g`).
        let value: Result<Dynamic, Box<EvalAltResult>> = {
            let mut g = g;
            match call {
                ClientCall::Gql { query, params } => g
                    .gql_from_host(&self.engine, query, params)
                    .map(Dynamic::from),
                ClientCall::Saved { name, args } if session => {
                    g.query_from_host(&self.engine, name, args)
                }
                ClientCall::Saved { name, args } => {
                    match g.query_from_host_reading(&self.engine, name, args) {
                        Ok(Some(value)) => Ok(value),
                        // A query that may write: only its definition was read.
                        Ok(None) => return None,
                        Err(err) => Err(err),
                    }
                }
                ClientCall::Script { text, params } => g.eval_from_host(&self.engine, text, params),
            }
        };
        let limits = &self.presets().limits;
        let mut out = match value {
            Ok(value) => self.outcome_of(lane, value, options, &render, failed)?,
            Err(err) => Outcome::failed(&script_error(
                &graphersal::script::map_eval_error(err, limits),
                limits,
            )),
        };
        unwind_guard.disarm();
        let mut committed = Committed::default();
        // The first failed read after the run: it turns the answer into an error (`changes` and
        // `mutated` still say what was committed), never an empty part.
        let mut read_error: Option<GraphError> = None;
        let ok = matches!(out, Outcome::Ok { .. });
        // Whether the run's unit committed (its counts are then the answer's counters).
        let mut unit_counts: Option<Option<MutationCounts>> = None;
        match (ok, mark) {
            (true, None) => {}
            (true, Some(mark)) => {
                // Read right before the commit: the counts come from the unit's undo log, which
                // the commit empties.
                let read = self.graph.run_changes(mark).and_then(|unit| {
                    let counts = self.graph.run_counts(mark)?;
                    Ok((unit, counts))
                });
                match read {
                    Ok((unit, counts)) => match self.graph.commit_run(mark) {
                        Ok(()) => {
                            committed.changes = Changes {
                                data: unit.data,
                                schema: unit.schema,
                                definitions: unit.definitions,
                            };
                            unit_counts = Some(counts);
                        }
                        Err(err) => {
                            // A failed commit rolled the unit back itself.
                            let code = err.code();
                            out = Outcome::failed_with(
                                &format_diagnostic(&TraverserError::from(err)),
                                code,
                            );
                        }
                    },
                    Err(err) => {
                        // Nothing is committed: the unit is rolled back, the read is the error.
                        if let Err(undone) = self.graph.rollback_run(
                            mark,
                            &RollbackReason::failed(&"the run's changes could not be read"),
                        ) {
                            read_error.get_or_insert(undone);
                        }
                        let code = err.code();
                        out = Outcome::failed_with(
                            &format_diagnostic(&TraverserError::from(err)),
                            code,
                        );
                    }
                }
            }
            (false, Some(mark)) => {
                if let Err(err) = self
                    .graph
                    .rollback_run(mark, &RollbackReason::failed(&"the playground run failed"))
                {
                    read_error.get_or_insert(err);
                }
            }
            (false, None) => {}
        }
        // A reader changed nothing (its call reads only); the position may have moved by
        // another thread's write.
        let seq_after = match session {
            false => None,
            true => match self.graph.last_commit_seq() {
                Ok(seq) => Some(seq),
                Err(err) => {
                    read_error.get_or_insert(err);
                    None
                }
            },
        };
        committed.mutated = seq_after.is_some_and(|seq| seq > seq_before);
        if committed.mutated {
            committed.commit_seq = seq_after;
        }
        let ok = matches!(out, Outcome::Ok { .. });
        committed.counters = match (ok, mark, unit_counts) {
            (false, _, _) => None,
            (true, Some(_), counts) => counts.flatten(),
            // A reader: the call reads only.
            (true, None, _) if !session => Some(MutationCounts::NONE),
            // No run unit: every traversal was a unit of its own; what they changed is not
            // counted (only that the position moved).
            (true, None, _) if committed.mutated => {
                committed.changes.data = true;
                None
            }
            (true, None, _) => Some(MutationCounts::NONE),
        };
        if let Some(err) = read_error {
            let code = err.code();
            out = Outcome::failed_with(&format_diagnostic(&TraverserError::from(err)), code);
            committed.counters = None;
        }
        Some(answer_of(out, committed, options.profile))
    }

    /// The outcome of the value a call answered, as the playground classifies the value of a
    /// run (`Session::classify`): a traversal runs now as the playground runs a traversal
    /// without a terminal (`execute(#{profile, profile_types})`), its rows written once; an
    /// execution's rows the same way; data (what a Rhai body computes: a list, a map, a scalar,
    /// elements, nothing) is written from the script value straight to JSON; the rest (the
    /// graph `g` itself, a profile, a schema, a visualizer's text, none of which a GQL call
    /// answers) is classified by the playground's code and its results taken from there. On
    /// [`Lane::Reader`] a traversal that may write runs nowhere: `None`.
    fn outcome_of(
        &self,
        lane: Lane,
        value: Dynamic,
        options: &QueryOptions,
        render: &RenderOptions,
        failed: impl FnOnce() -> String,
    ) -> Option<Outcome> {
        let graph_value = value
            .read_lock::<ScriptGraphTraversalSource>()
            .is_some_and(|source| source.is_graph_value());
        if graph_value
            || value.is::<TraversalMetrics>()
            || value.is::<RenderedText>()
            || (value.is_map() && schema_of_value(&value).is_some())
        {
            return Some(self.classified(value, graph_value, options, render, failed));
        }
        let value = match value.try_cast_result::<ScriptGraphTraversalSource>() {
            Ok(mut traversal) => {
                let mut opts = graphersal::script::rhai::Map::new();
                opts.insert("profile".into(), Dynamic::from_bool(options.profile));
                if options.profile && !options.profile_types.is_empty() {
                    let types: graphersal::script::rhai::Array = options
                        .profile_types
                        .iter()
                        .map(|t| Dynamic::from(t.clone()))
                        .collect();
                    opts.insert("profile_types".into(), Dynamic::from_array(types));
                }
                let exec = match lane {
                    Lane::Session => traversal.execute_dynamic(Dynamic::from_map(opts)),
                    Lane::Reader => traversal.execute_dynamic_reading(Dynamic::from_map(opts))?,
                };
                return Some(execution_outcome(exec, options.limit, failed));
            }
            Err(value) => value,
        };
        let value = match value.try_cast_result::<ScriptExecution>() {
            Ok(exec) => return Some(execution_outcome(exec, options.limit, failed)),
            Err(value) => value,
        };
        // A value the script computed: no results, a list's items, else the one value.
        let count = if value.is_unit() {
            0
        } else {
            value
                .read_lock::<graphersal::script::rhai::Array>()
                .map_or(1, |items| items.len())
        };
        if let Some(out) = Outcome::too_many(count, options.limit, None) {
            return Some(out);
        }
        let mut body = String::from("{\"results\":");
        Some(
            match write_script_results_json_with(
                &value,
                self.presets().limits.max_value_depth,
                ValueEncoding::Typed,
                &mut body,
            ) {
                Ok(()) => Outcome::Ok {
                    body,
                    profile: None,
                    columns: None,
                },
                Err(err) => Outcome::failed_with(&format_diagnostic(&err), err.code()),
            },
        )
    }

    /// The outcome of a value only the playground's classification knows (`outcome_of`): its
    /// `execution` part's results or error. A graph value (`graph_value`) is the one result
    /// `graphersal:Graph` of the typed encoding (its listing `{vertices, edges}` typed); the
    /// other results (a profile, a schema document, a visualizer's text) are JSON documents and
    /// taken as they are.
    fn classified(
        &self,
        value: Dynamic,
        graph_value: bool,
        options: &QueryOptions,
        render: &RenderOptions,
        failed: impl FnOnce() -> String,
    ) -> Outcome {
        let classified = self.classify(value, None, &run_options_of(options), render);
        if graph_value && classified.is_ok() {
            if let Some(out) = Outcome::too_many(classified.results().len(), options.limit, None) {
                return out;
            }
            let mut body = String::from("{\"results\":[");
            for (index, listing) in classified.results().iter().enumerate() {
                if index > 0 {
                    body.push(',');
                }
                // The tag of a graph value in the typed encoding (the engine writes the same
                // for a graph value among an execution's results).
                body.push_str("{\"@type\":\"graphersal:Graph\",\"@value\":");
                if let Err(err) =
                    graphersal::script::write_value_json(listing, ValueEncoding::Typed, &mut body)
                {
                    return Outcome::failed_with(&format_diagnostic(&err), err.code());
                }
                body.push('}');
            }
            body.push(']');
            return Outcome::Ok {
                body,
                profile: None,
                columns: None,
            };
        }
        let mut execution: Value = match serde_json::from_str(classified.execution()) {
            Ok(execution) => execution,
            Err(err) => {
                return Outcome::failed_with(
                    &format!("malformed engine answer: {err}"),
                    ErrorCode::INTERNAL_ERROR,
                );
            }
        };
        let profile = match execution.get("profile") {
            None | Some(Value::Null) => None,
            Some(profile) => Some(profile.to_string()),
        };
        if classified.is_ok() {
            let results = match execution.get_mut("results").map(Value::take) {
                Some(results @ Value::Array(_)) => results,
                _ => Value::Array(Vec::new()),
            };
            let count = results.as_array().map_or(0, Vec::len);
            if let Some(out) = Outcome::too_many(count, options.limit, profile.clone()) {
                return out;
            }
            let mut body = String::from("{\"results\":");
            body.push_str(&results.to_string());
            Outcome::Ok {
                body,
                profile,
                columns: None,
            }
        } else {
            let problem = match execution.get("error") {
                Some(error) if error.is_object() => problem_of_error(error),
                _ => Problem::new(codes::OPERATION_FAILED, failed()),
            };
            Outcome::Failed {
                problem: Box::new(problem),
                profile,
            }
        }
    }
}

/// The outcome of an execution: its rows written once into the answer's start (when there are
/// no more than `limit`, `options.limit`), or its error with the partial profile.
fn execution_outcome(
    mut exec: ScriptExecution,
    limit: Option<u64>,
    failed: impl FnOnce() -> String,
) -> Outcome {
    let profile = exec.profile_json();
    if !exec.is_ok() {
        let problem = match exec
            .error_json()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            Some(error) => problem_of_error(&error),
            None => Problem::new(codes::OPERATION_FAILED, failed()),
        };
        return Outcome::Failed {
            problem: Box::new(problem),
            profile,
        };
    }
    if let Some(out) = Outcome::too_many(exec.result_count(), limit, profile.clone()) {
        return out;
    }
    let mut body = String::from("{\"results\":");
    let columns = exec
        .columns()
        .map(|columns| columns.iter().map(|c| c.to_string()).collect());
    match exec.write_results_json_with(&mut body, ValueEncoding::Typed) {
        Ok(()) => Outcome::Ok {
            body,
            profile,
            columns,
        },
        // The values the execution reported cannot be written: the run's answer is that error,
        // never an empty result list.
        Err(err) => Outcome::failed_with(&err.to_string(), err.code()),
    }
}

/// The answer `answer` of the client path with its `results` turned back into plain value JSON
/// ([`untyped`]): what the differential tests compare with the call text's answer, which the
/// playground's `/execute` path writes untyped.
#[cfg(test)]
pub(crate) fn untyped_answer(mut answer: Value) -> Value {
    if let Some(results) = answer.get_mut("results") {
        *results = untyped(results.take());
    }
    answer
}

/// A value of the typed API encoding as plain value JSON (`graphersal::script::ValueEncoding`):
/// a vertex or an edge as untyped GraphSON (`inV`/`outV`, `labels` only beside a second label),
/// a path as its objects, a uuid or temporal value as its text, an `g:Int64` as the number, a
/// vector as its values, `graphersal:Object`/`graphersal:Graph` as their payload; `g:Double`,
/// `g:Map` (its entries plain) and `graphersal:BlobRef` stay tagged, as in value JSON.
#[cfg(test)]
pub(crate) fn untyped(value: Value) -> Value {
    use serde_json::{Map, json};
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(untyped).collect()),
        Value::Object(map) if map.contains_key("@type") => {
            let tag = map["@type"].as_str().unwrap_or_default().to_string();
            let payload = map.get("@value").cloned().unwrap_or(Value::Null);
            match tag.as_str() {
                "g:Int64" => {
                    let text = payload.as_str().expect("g:Int64 holds its text");
                    json!(text.parse::<i64>().expect("an int64"))
                }
                "g:Double" | "graphersal:BlobRef" => Value::Object(map),
                "g:Map" => {
                    json!({"@type": "g:Map", "@value": untyped(payload)})
                }
                // The payload's own keys are literal (its `@type` is the user's).
                "graphersal:Object" => match payload {
                    Value::Object(fields) => {
                        Value::Object(fields.into_iter().map(|(k, v)| (k, untyped(v))).collect())
                    }
                    other => other,
                },
                "graphersal:Graph" => untyped(payload),
                "g:Path" => untyped(payload["objects"].clone()),
                "g:Vertex" => {
                    let mut out = Map::new();
                    out.insert("id".into(), payload["id"].clone());
                    out.insert("label".into(), payload["label"].clone());
                    let labels = payload["labels"].as_array().cloned().unwrap_or_default();
                    if labels.len() > 1 {
                        out.insert("labels".into(), Value::Array(labels));
                    }
                    out.insert("properties".into(), untyped(payload["properties"].clone()));
                    Value::Object(out)
                }
                "g:Edge" => json!({
                    "id": payload["id"],
                    "label": payload["label"],
                    "inVLabel": payload["in_v_label"],
                    "outVLabel": payload["out_v_label"],
                    "inV": payload["in_v"],
                    "outV": payload["out_v"],
                    "properties": untyped(payload["properties"].clone()),
                }),
                // A uuid, a temporal value, a vector: read back exactly, written plain.
                _ => {
                    let value = TypedValue::deserialize(&Value::Object(map))
                        .expect("a data tag of the typed encoding")
                        .into_value();
                    serde_json::to_value(&value).expect("plain value JSON")
                }
            }
        }
        Value::Object(map) => {
            Value::Object(map.into_iter().map(|(k, v)| (k, untyped(v))).collect())
        }
        other => other,
    }
}

#[cfg(test)]
mod columns_tests {
    use super::*;
    use graphersal::GraphSource;
    use graphersal::auth::AllowAll;
    use graphersal::script::engine_with_options;

    fn outcome(query: &str) -> Outcome {
        let graph = Arc::new(GraphSource::tinkerpop_modern());
        let engine = engine_with_options(&Default::default(), Arc::new(AllowAll), &[]);
        let mut g = ScriptGraphTraversalSource::host_source(graph, &[], Arc::new(AllowAll), false);
        let exec = g
            .gql_from_host(&engine, query, vec![])
            .expect("a GQL call")
            .execute();
        execution_outcome(exec, None, || "failed".to_string())
    }

    #[test]
    fn the_outcome_of_a_gql_query_carries_its_return_columns() {
        let out = outcome("MATCH (p:person) WHERE p.age > 1000 RETURN p.name AS who, p.age");
        assert_eq!(
            out.columns().map(<[String]>::to_vec),
            Some(vec!["who".to_string(), "p.age".to_string()])
        );
    }
}
