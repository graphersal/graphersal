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
//! query's definition is read once, by the call itself. The answer `{ok, results | error,
//! mutated, changes, counters, commit_seq}` (plus `profile` when asked) is written as JSON text once: the rows of a
//! returned traversal straight from the execution's values (the engine's value codec), a value a
//! Rhai body computed straight from the script value
//! ([`graphersal::script::write_script_results_json`]), with no display, no graph info, no
//! subgraph and no copy of the results.

use std::sync::Arc;

use graphersal::auth::Authorizer;
use graphersal::changes::RollbackReason;
use graphersal::error::ErrorCode;
use graphersal::exec::CancelToken;
use graphersal::prelude::*;
use graphersal::profile::TraversalMetrics;
use graphersal::script::rhai::{Dynamic, EvalAltResult};
use graphersal::script::{
    RenderedText, ScriptExecution, ScriptGraphTraversalSource, render_scope_options,
    schema_of_value, write_script_results_json,
};
use graphersal::storage::{AnyGraph, MutationCounts};
use serde_json::Value;

use crate::error::SessionError;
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
/// value; `null` for none). Typed exactly as the call text types them through Rhai literals
/// ([`crate::queries::gql_call_text`]): `null` -> null, a boolean, an integer that fits in an
/// `i64` -> an integer, any other number -> a float, a string -> a string (never sniffed for a
/// date, uuid, ...), an array -> a list, an object -> a map with its keys in name order. `what`
/// names the parameters in the error of a non-object, which reads like the call text's.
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
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(int), _) => ElementProperty::from(int),
            (None, Some(float)) if float.is_finite() => ElementProperty::from(float),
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
    /// `body` holds `{"ok":true,"results":[..]` (the rows written once); the profile's JSON.
    Ok {
        body: String,
        profile: Option<String>,
    },
    /// The error object's JSON text and the (partial) profile's.
    Failed {
        error: String,
        profile: Option<String>,
    },
}

impl Outcome {
    fn failed(error: &Value) -> Self {
        Outcome::Failed {
            error: error.to_string(),
            profile: None,
        }
    }

    fn failed_with(diagnostic: &str, code: ErrorCode) -> Self {
        Self::failed(&error_of_diagnostic(diagnostic, code))
    }
}

/// The answer text: the envelope around the outcome. `profile`: whether the answer carries
/// one (`options.profile`).
fn answer_text(out: Outcome, committed: Committed, profile: bool) -> String {
    let (mut text, profile_json) = match out {
        Outcome::Ok { body, profile } => (body, profile),
        Outcome::Failed { error, profile } => {
            let mut text = String::with_capacity(error.len() + 96);
            text.push_str("{\"ok\":false,\"error\":");
            text.push_str(&error);
            (text, profile)
        }
    };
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
    if profile {
        text.push_str(",\"profile\":");
        text.push_str(profile_json.as_deref().unwrap_or("null"));
    }
    text.push('}');
    text
}

impl Session {
    /// One run of `call` on the client path (module docs), stopped by `cancel`, answered as
    /// the JSON text of `{ok, results | error, mutated, changes, counters, commit_seq}` (plus `profile` with
    /// `options.profile`); `failed` names a failure the engine answers no error object for.
    pub(crate) fn run_client(
        &mut self,
        call: ClientCall<'_>,
        options: &RunOptions,
        authorizer: Arc<dyn Authorizer>,
        cancel: &CancelToken,
        failed: impl FnOnce() -> String,
    ) -> String {
        let profile = options.profile;
        match self.run_client_on(Lane::Session, call, options, authorizer, cancel, failed) {
            Some(answer) => answer,
            // Not reached: only a reader hands a call back.
            None => answer_text(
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
        options: &RunOptions,
        authorizer: Arc<dyn Authorizer>,
        cancel: &CancelToken,
        failed: impl FnOnce() -> String,
    ) -> Option<String> {
        // A reader never runs a script text: whether it writes is not decided here.
        if lane == Lane::Reader && matches!(call, ClientCall::Script { .. }) {
            return None;
        }
        // Like `execute_with_cancel`: a call cancelled while it waited runs nothing.
        if cancel.is_cancelled() {
            return Some(answer_text(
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
        if lane == Lane::Session {
            self.run_due_checkpoint();
        }
        answer
    }

    fn client_in_scope(
        &mut self,
        lane: Lane,
        call: ClientCall<'_>,
        options: &RunOptions,
        authorizer: Arc<dyn Authorizer>,
        failed: impl FnOnce() -> String,
    ) -> Option<String> {
        let started = web_time::Instant::now();
        *self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(started);
        // The options of an API run's scope (`run_for_api`): one row and item displayed, which
        // nothing here renders; the spelling of the profile and the errors.
        let render = RunOptions {
            max_rows: Some(1),
            max_items: Some(1),
            no_limit: false,
            ..options.clone()
        }
        .render_options();
        let any: Arc<dyn AnyGraph> = self.graph.clone();
        // The served graph's embedding models are those of `embed(text)` too.
        graphersal::script::set_engine_graph(&mut self.engine, any.clone());
        let mut scope_options = self.presets().option_slice();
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
            Some(answer_text(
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
        Some(answer_text(out, committed, options.profile))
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
        options: &RunOptions,
        render: &graphersal::exec::RenderOptions,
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
            return Some(self.classified(value, options, render, failed));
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
                return Some(execution_outcome(exec, failed));
            }
            Err(value) => value,
        };
        let value = match value.try_cast_result::<ScriptExecution>() {
            Ok(exec) => return Some(execution_outcome(exec, failed)),
            Err(value) => value,
        };
        let mut body = String::from("{\"ok\":true,\"results\":");
        Some(
            match write_script_results_json(
                &value,
                self.presets().limits.max_value_depth,
                &mut body,
            ) {
                Ok(()) => Outcome::Ok {
                    body,
                    profile: None,
                },
                Err(err) => Outcome::failed_with(&format_diagnostic(&err), err.code()),
            },
        )
    }

    /// The outcome of a value only the playground's classification knows (`outcome_of`): its
    /// `execution` part's results or error.
    fn classified(
        &self,
        value: Dynamic,
        options: &RunOptions,
        render: &graphersal::exec::RenderOptions,
        failed: impl FnOnce() -> String,
    ) -> Outcome {
        let classified = self.classify(value, None, options, render);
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
            let mut body = String::from("{\"ok\":true,\"results\":");
            body.push_str(&results.to_string());
            Outcome::Ok { body, profile }
        } else {
            let error = match execution.get("error") {
                Some(error) if error.is_object() => error.to_string(),
                _ => serde_json::json!({
                    "message": failed(),
                    "code": ErrorCode::OPERATION_FAILED.get(),
                })
                .to_string(),
            };
            Outcome::Failed { error, profile }
        }
    }
}

/// The outcome of an execution: its rows written once into the answer's start, or its error
/// with the partial profile.
fn execution_outcome(mut exec: ScriptExecution, failed: impl FnOnce() -> String) -> Outcome {
    let profile = exec.profile_json();
    if !exec.is_ok() {
        let error = exec.error_json().unwrap_or_else(|| {
            serde_json::json!({ "message": failed(), "code": ErrorCode::OPERATION_FAILED.get() })
                .to_string()
        });
        return Outcome::Failed { error, profile };
    }
    let mut body = String::from("{\"ok\":true,\"results\":");
    match exec.write_results_json(&mut body) {
        Ok(()) => Outcome::Ok { body, profile },
        // The values the execution reported cannot be written: the run's answer is that error,
        // never an empty result list.
        Err(err) => Outcome::failed_with(&err.to_string(), err.code()),
    }
}
