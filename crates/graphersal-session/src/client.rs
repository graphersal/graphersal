//! The client path of the HTTP API: `POST /api/v1/gql` ([`Session::run_gql_text`]) and a saved
//! query written in GQL called through `POST /api/v1/query` ([`Session::run_saved_query_text`])
//! run without any Rhai text and without the playground's response.
//!
//! The JSON parameters become engine values directly ([`json_params`], typed exactly as the call
//! text `g.gql("..", #{..})` / `g.query("..", #{..})` types them through Rhai literals); the
//! query runs as the call in a script would ([`ScriptGraphTraversalSource::gql_from_host`],
//! [`ScriptGraphTraversalSource::gql_query_from_host`] on the session source `g` of
//! [`ScriptGraphTraversalSource::host_source`], with the session's presets, authorizer, script
//! limits and `now()`), as ONE run like [`Session::execute_with_cancel`]: the same whole-run
//! unit, commit and rollback, cancellation, workload channel and automatic checkpoint. The
//! answer `{ok, results | error, mutated, changes}` (plus `profile` when asked) is written as
//! JSON text once: the rows straight from the execution's values (the engine's value codec),
//! with no display, no graph info, no subgraph and no copy of the results.

use std::sync::Arc;

use graphersal::auth::Authorizer;
use graphersal::changes::RollbackReason;
use graphersal::exec::CancelToken;
use graphersal::prelude::*;
use graphersal::script::rhai::{Dynamic, EvalAltResult};
use graphersal::script::{ScriptExecution, ScriptGraphTraversalSource, render_scope_options};
use graphersal::storage::AnyGraph;
use serde_json::Value;

use crate::error::SessionError;
use crate::session::{CANCELLED_DIAGNOSTIC, RunUnitGuard, error_of_diagnostic, script_error};
use crate::{RunOptions, Session};

/// How deep the parameters of a call may nest: the bound of the call text's Rhai literals
/// ([`crate::queries::gql_call_text`]), so both paths refuse the same requests.
const MAX_PARAM_DEPTH: usize = 128;

/// A call of the client path.
pub(crate) enum ClientCall<'a> {
    /// `g.gql(query, params)`.
    Gql {
        query: &'a str,
        params: Vec<(CompactString, ElementProperty)>,
    },
    /// `g.query(name, args)` of a saved query written in GQL.
    SavedGql {
        name: &'a str,
        args: Vec<(CompactString, ElementProperty)>,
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
        other => Err(format!(
            "{what} are a JSON object (parameter name -> value), not {}",
            match other {
                Value::Array(_) => "an array",
                Value::String(_) => "a string",
                Value::Number(_) => "a number",
                _ => "a boolean",
            }
        )
        .into()),
    }
}

/// One parameter value at nesting `depth` (the parameters' object is 0).
fn json_value(value: &Value, depth: usize) -> Result<ElementProperty, SessionError> {
    if depth > MAX_PARAM_DEPTH {
        return Err(format!("the arguments nest deeper than {MAX_PARAM_DEPTH} levels").into());
    }
    Ok(match value {
        Value::Null => ElementProperty::Null,
        Value::Bool(b) => ElementProperty::Boolean(*b),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(int), _) => ElementProperty::from(int),
            (None, Some(float)) if float.is_finite() => ElementProperty::from(float),
            _ => return Err(format!("the number {n} has no Rhai literal").into()),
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

    fn failed_with(diagnostic: &str) -> Self {
        Self::failed(&error_of_diagnostic(diagnostic))
    }
}

/// The answer text: the envelope around the outcome. `profile`: whether the answer carries
/// one (`options.profile`).
fn answer_text(out: Outcome, mutated: bool, changes: Changes, profile: bool) -> String {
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
    text.push_str(if mutated { "true" } else { "false" });
    text.push_str(",\"changes\":");
    changes.write(&mut text);
    if profile {
        text.push_str(",\"profile\":");
        text.push_str(profile_json.as_deref().unwrap_or("null"));
    }
    text.push('}');
    text
}

impl Session {
    /// One run of `call` on the client path (module docs), stopped by `cancel`, answered as
    /// the JSON text of `{ok, results | error, mutated, changes}` (plus `profile` with
    /// `options.profile`); `failed` names a failure the engine answers no error object for.
    pub(crate) fn run_client(
        &mut self,
        call: ClientCall<'_>,
        options: &RunOptions,
        authorizer: Arc<dyn Authorizer>,
        cancel: &CancelToken,
        failed: impl FnOnce() -> String,
    ) -> String {
        // Like `execute_with_cancel`: a call cancelled while it waited runs nothing.
        if cancel.is_cancelled() {
            return answer_text(
                Outcome::failed_with(CANCELLED_DIAGNOSTIC),
                false,
                Changes::default(),
                options.profile,
            );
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
                cancel.scope(|| self.client_in_scope(call, options, authorizer, failed))
            });
        *self
            .run_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = previous;
        self.run_due_checkpoint();
        answer
    }

    fn client_in_scope(
        &mut self,
        call: ClientCall<'_>,
        options: &RunOptions,
        authorizer: Arc<dyn Authorizer>,
        failed: impl FnOnce() -> String,
    ) -> String {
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
        let mut g = ScriptGraphTraversalSource::host_source(
            any,
            &scope_options,
            authorizer,
            self.presets().ceilings,
        );
        drop(scope_options);
        let refused = |err: GraphError| {
            let diagnostic = format_diagnostic(&TraverserError::from(err));
            answer_text(
                Outcome::failed_with(&diagnostic),
                false,
                Changes::default(),
                options.profile,
            )
        };
        // Read before the run: a graph that cannot be read runs nothing.
        let seq_before = match self.graph.last_commit_seq() {
            Ok(seq) => seq,
            Err(err) => return refused(err),
        };
        // The whole run is one unit, as for `execute_in_scope`.
        let mark = if self.read_only_runs {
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
        let value: Result<Dynamic, Box<EvalAltResult>> = match call {
            ClientCall::Gql { query, params } => g
                .gql_from_host(&self.engine, query, params)
                .map(Dynamic::from),
            ClientCall::SavedGql { name, args } => g
                .gql_query_from_host(&self.engine, name, args)
                .and_then(|value| {
                    value.ok_or_else(|| {
                        format!("the saved query \"{name}\" is not written in GQL").into()
                    })
                }),
        };
        drop(g);
        let limits = &self.presets().limits;
        let mut out = match value {
            Ok(value) => self.outcome_of(value, options, failed),
            Err(err) => Outcome::failed(&script_error(
                &graphersal::script::map_eval_error(err, limits),
                limits,
            )),
        };
        unwind_guard.disarm();
        let mut changes = Changes::default();
        // The first failed read after the run: it turns the answer into an error (`changes` and
        // `mutated` still say what was committed), never an empty part.
        let mut read_error: Option<GraphError> = None;
        let ok = matches!(out, Outcome::Ok { .. });
        match (ok, mark) {
            (true, None) => {
                // No run unit: every traversal was a unit of its own.
                if self.graph.last_commit_seq().ok() != Some(seq_before) {
                    changes.data = true;
                }
            }
            (true, Some(mark)) => {
                let committed = self.graph.run_changes(mark).and_then(|unit| {
                    changes = Changes {
                        data: unit.data,
                        schema: unit.schema,
                        definitions: unit.definitions,
                    };
                    self.graph.commit_run(mark)
                });
                if let Err(err) = committed {
                    // A failed commit rolled the unit back itself.
                    changes = Changes::default();
                    out = Outcome::failed_with(&format_diagnostic(&TraverserError::from(err)));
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
        let mutated = match self.graph.last_commit_seq() {
            Ok(seq) => seq > seq_before,
            Err(err) => {
                read_error.get_or_insert(err);
                false
            }
        };
        if let Some(err) = read_error {
            out = Outcome::failed_with(&format_diagnostic(&TraverserError::from(err)));
        }
        answer_text(out, mutated, changes, options.profile)
    }

    /// The outcome of the value a call answered: a traversal runs now as the playground runs a
    /// traversal without a terminal (`execute(#{profile, profile_types})`), its rows written
    /// once; any other value (no GQL call answers one) is its results.
    fn outcome_of(
        &self,
        value: Dynamic,
        options: &RunOptions,
        failed: impl FnOnce() -> String,
    ) -> Outcome {
        match value.try_cast_result::<ScriptGraphTraversalSource>() {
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
                let exec = traversal.execute_dynamic(Dynamic::from_map(opts));
                execution_outcome(exec, failed)
            }
            Err(value) => {
                let is_list = value.is_array();
                let results = if value.is_unit() {
                    Vec::new()
                } else {
                    match graphersal::script::script_value_to_property(
                        value,
                        self.presets().limits.max_value_depth,
                    ) {
                        Ok(ElementProperty::Array(items)) if is_list => items,
                        Ok(other) => vec![other],
                        Err(err) => return Outcome::failed_with(&format_diagnostic(&err)),
                    }
                };
                let mut body = String::from("{\"ok\":true,\"results\":");
                body.push_str(&crate::display::values_json(&results));
                Outcome::Ok {
                    body,
                    profile: None,
                }
            }
        }
    }
}

/// The outcome of an execution: its rows written once into the answer's start, or its error
/// with the partial profile.
fn execution_outcome(mut exec: ScriptExecution, failed: impl FnOnce() -> String) -> Outcome {
    let profile = exec.profile_json();
    if !exec.is_ok() {
        let error = exec
            .error_json()
            .unwrap_or_else(|| serde_json::json!({ "message": failed() }).to_string());
        return Outcome::Failed { error, profile };
    }
    let mut body = String::from("{\"ok\":true,\"results\":");
    match exec.write_results_json(&mut body) {
        Ok(()) => Outcome::Ok { body, profile },
        // The values the execution reported cannot be written: the run's answer is that error,
        // never an empty result list.
        Err(err) => Outcome::failed_with(&err.to_string()),
    }
}
