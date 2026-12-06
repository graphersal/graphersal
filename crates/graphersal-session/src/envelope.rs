//! ONE request and ONE answer for the public query endpoints of the HTTP API: `POST
//! /api/v1/gql`, `/gremlin` and `/query` (the dev server's and every host's built on
//! graphersal-serve), and the WebAssembly engine's `runSavedQuery`.
//!
//! **Request.** [`QueryRequest`] `{query, params?, options?, run_id?}` (`/gql`, `/gremlin`) and
//! [`SavedQueryRequest`] `{name, params?, options?, run_id?}` (`/query`), with the
//! [`QueryOptions`] `{profile, profile_types, spelling, limit, timeout_ms}`. Every key is
//! snake_case; an unknown key, at the top or in `options` (the display keys of `/api/ui/execute`
//! such as `max_rows` included), is refused with `400` code `0004` `unknown_field` and
//! `details.field` naming it, so a field a later version adds is never silently ignored by an
//! older one. Read one with [`QueryRequest::from_json_text`] / [`SavedQueryRequest::from_json_text`]
//! (the codes of every refusal are listed there).
//!
//! **Answer.** [`ApiAnswer`]: status `200` with `{results, columns?, mutated, changes, counters,
//! commit_seq, run_id?, profile?}` (`columns` only for a GQL query, `run_id` echoed when the
//! request named one, `profile` when `options.profile` asked for it), or the status of the
//! failure's code with its problem document (RFC 9457, `application/problem+json`;
//! [`crate::problem`]), whose extension `profile` holds the partial profile when it was asked
//! for. There is no `ok` key: the status says it.
// `Problem` is the public error of the whole API; boxing it would change its signatures.
#![allow(clippy::result_large_err)]

use serde::Deserialize;
use serde_json::{Map, Value};

use graphersal::exec::Spelling;

use crate::problem::{PROBLEM_CONTENT_TYPE, Problem, codes};

/// The largest `run_id` (`2^53 - 1`, exact in every JSON parser).
pub const MAX_RUN_ID: u64 = (1 << 53) - 1;

/// The keys of [`QueryOptions`], in the order the docs list them.
const OPTION_KEYS: [&str; 5] = [
    "profile",
    "profile_types",
    "spelling",
    "limit",
    "timeout_ms",
];

/// The keys of a [`QueryRequest`].
const QUERY_KEYS: [&str; 4] = ["query", "params", "options", "run_id"];

/// The keys of a [`SavedQueryRequest`].
const SAVED_QUERY_KEYS: [&str; 4] = ["name", "params", "options", "run_id"];

/// The `options` of a query request ([`QueryRequest`], [`SavedQueryRequest`]); every key
/// optional, snake_case, an unknown one refused.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct QueryOptions {
    /// Collect the traversal metrics of the run and answer them as `profile`.
    pub profile: bool,
    /// Extra metric sections, e.g. `["memory"]`; ignored without `profile`.
    pub profile_types: Vec<String>,
    /// Spelling of step names in the profile and the error texts: `"snake"` (default) or
    /// `"camel"`.
    pub spelling: Spelling,
    /// The most results the answer may hold: a run that answers more fails with `422` code
    /// `6005` `result_too_large` (a write is rolled back) instead of sending them. `None`: no
    /// limit.
    pub limit: Option<u64>,
    /// The run's time budget in milliseconds: its traversals' `evaluationTimeout` and the budget
    /// of the script code between them become the smaller of this and the host's presets (a
    /// request never raises a preset). At least `1`. `None`: the presets alone.
    pub timeout_ms: Option<u64>,
}

impl QueryOptions {
    /// No option set: no profile, snake spelling, no limit, the presets' timeouts.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`Self::profile`].
    pub fn with_profile(mut self, profile: bool) -> Self {
        self.profile = profile;
        self
    }

    /// Sets [`Self::profile_types`].
    pub fn with_profile_types(mut self, types: Vec<String>) -> Self {
        self.profile_types = types;
        self
    }

    /// Sets [`Self::spelling`].
    pub fn with_spelling(mut self, spelling: Spelling) -> Self {
        self.spelling = spelling;
        self
    }

    /// Sets [`Self::limit`].
    pub fn with_limit(mut self, limit: Option<u64>) -> Self {
        self.limit = limit;
        self
    }

    /// Sets [`Self::timeout_ms`].
    pub fn with_timeout_ms(mut self, timeout_ms: Option<u64>) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// The options of the JSON value `value` (an object; `null`: none): an unknown key `0004`
    /// with `details.field` `options.<key>`, a value of the wrong type or out of range `1030`
    /// `invalid_option`, a non-object `0005`.
    pub fn from_json(value: &Value) -> Result<Self, Problem> {
        let map = match value {
            Value::Null => return Ok(Self::default()),
            Value::Object(map) => map,
            _ => {
                return Err(Problem::new(
                    codes::INVALID_REQUEST_BODY,
                    "\"options\" is a JSON object",
                )
                .with_detail_field("field", Value::from("options")));
            }
        };
        refuse_unknown(map, &OPTION_KEYS, "options.", "the query options")?;
        let options: QueryOptions = serde_json::from_value(value.clone()).map_err(|err| {
            Problem::new(codes::INVALID_OPTION, format!("invalid options: {err}"))
        })?;
        if options.timeout_ms == Some(0) {
            return Err(Problem::new(
                codes::INVALID_OPTION,
                "options.timeout_ms is at least 1 (milliseconds); leave it out for the host's \
                 presets",
            )
            .with_detail_field("field", Value::from("options.timeout_ms")));
        }
        Ok(options)
    }
}

/// The body of `POST /api/v1/gql` and `/gremlin`: `{query, params?, options?, run_id?}`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct QueryRequest {
    /// The query text (GQL, or Gremlin in Rhai); not empty.
    pub query: String,
    /// The parameters: a JSON object (name -> value in the typed value encoding), or `null`.
    pub params: Value,
    /// The run's options.
    pub options: QueryOptions,
    /// The caller's run id (`0` to [`MAX_RUN_ID`]), echoed in the answer.
    pub run_id: Option<u64>,
}

impl QueryRequest {
    /// The request of `query` with no parameters, default options and no run id.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            params: Value::Null,
            options: QueryOptions::default(),
            run_id: None,
        }
    }

    /// Reads a request body (module docs). Refusals, all `400`: an integer literal beyond the
    /// `i64` range `1004` (`crate::queries::check_integer_literals`), malformed JSON `0002`, a
    /// body that is no object, a missing or empty `query`, `params` that are no object or
    /// `options` that are no object `0005` (`details.field`), an unknown key `0004`
    /// (`details.field`), an invalid option `1030`, a `run_id` that is no integer from `0` to
    /// [`MAX_RUN_ID`] `1041`.
    pub fn from_json_text(text: &str) -> Result<Self, Problem> {
        let map = body_object(text, &QUERY_KEYS)?;
        Ok(Self {
            query: required_text(&map, "query", "the query text")?,
            params: params_of(&map)?,
            options: QueryOptions::from_json(map.get("options").unwrap_or(&Value::Null))?,
            run_id: run_id_of(&map)?,
        })
    }
}

/// The body of `POST /api/v1/query`: `{name, params?, options?, run_id?}`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SavedQueryRequest {
    /// The saved query's name; not empty.
    pub name: String,
    /// Its arguments: a JSON object (parameter name -> value in the typed value encoding), or
    /// `null`.
    pub params: Value,
    /// The run's options.
    pub options: QueryOptions,
    /// The caller's run id (`0` to [`MAX_RUN_ID`]), echoed in the answer.
    pub run_id: Option<u64>,
}

impl SavedQueryRequest {
    /// The request of the saved query `name` with no arguments, default options and no run id.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            params: Value::Null,
            options: QueryOptions::default(),
            run_id: None,
        }
    }

    /// Reads a request body: the refusals of [`QueryRequest::from_json_text`], with `name` in
    /// place of `query`.
    pub fn from_json_text(text: &str) -> Result<Self, Problem> {
        let map = body_object(text, &SAVED_QUERY_KEYS)?;
        Ok(Self {
            name: required_text(&map, "name", "the saved query's name")?,
            params: params_of(&map)?,
            options: QueryOptions::from_json(map.get("options").unwrap_or(&Value::Null))?,
            run_id: run_id_of(&map)?,
        })
    }
}

/// The object of a request body with only `keys`.
fn body_object(text: &str, keys: &[&str]) -> Result<Map<String, Value>, Problem> {
    crate::queries::check_integer_literals(text).map_err(Problem::from)?;
    let body: Value = serde_json::from_str(text).map_err(|err| {
        Problem::new(codes::MALFORMED_JSON, format!("malformed JSON body: {err}"))
    })?;
    let Value::Object(map) = body else {
        return Err(Problem::new(
            codes::INVALID_REQUEST_BODY,
            "the body must be a JSON object",
        ));
    };
    refuse_unknown(&map, keys, "", "the request body")?;
    Ok(map)
}

/// `0004` for the first key of `map` not among `keys`; `prefix` is put before it in
/// `details.field`.
fn refuse_unknown(
    map: &Map<String, Value>,
    keys: &[&str],
    prefix: &str,
    what: &str,
) -> Result<(), Problem> {
    let Some(unknown) = map.keys().find(|key| !keys.contains(&key.as_str())) else {
        return Ok(());
    };
    Err(Problem::new(
        codes::UNKNOWN_FIELD,
        format!(
            "unknown field \"{prefix}{unknown}\": {what} takes only {}",
            keys.join(", ")
        ),
    )
    .with_help("Every key of the HTTP API is snake_case (`run_id`, `profile_types`); the display options of the playground (`max_rows`, `offset`, ...) do not apply to these endpoints.")
    .with_detail_field("field", Value::String(format!("{prefix}{unknown}"))))
}

/// The non-empty text `key` of `map` (`0005` when it is missing, empty or no text).
fn required_text(map: &Map<String, Value>, key: &str, what: &str) -> Result<String, Problem> {
    match map.get(key).and_then(Value::as_str) {
        Some(text) if !text.trim().is_empty() => Ok(text.to_string()),
        _ => Err(Problem::new(
            codes::INVALID_REQUEST_BODY,
            format!("\"{key}\" is required: {what}, a non-empty text"),
        )
        .with_detail_field("field", Value::from(key))),
    }
}

/// `params` of `map`: an object or `null` (absent: `null`), else `0005`.
fn params_of(map: &Map<String, Value>) -> Result<Value, Problem> {
    match map.get("params") {
        None => Ok(Value::Null),
        Some(params @ (Value::Null | Value::Object(_))) => Ok(params.clone()),
        Some(_) => Err(Problem::new(
            codes::INVALID_REQUEST_BODY,
            "\"params\" is a JSON object (parameter name -> value)",
        )
        .with_detail_field("field", Value::from("params"))),
    }
}

/// `run_id` of `map` (absent or `null`: none), else `1041`.
fn run_id_of(map: &Map<String, Value>) -> Result<Option<u64>, Problem> {
    match map.get("run_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.as_u64().is_some_and(|id| id <= MAX_RUN_ID) => Ok(n.as_u64()),
        Some(_) => Err(Problem::new(
            codes::INVALID_RUN_ID,
            format!("run_id must be an integer from 0 to {MAX_RUN_ID}"),
        )
        .with_detail_field("field", Value::from("run_id"))),
    }
}

/// The answer of a query run (module docs): its status, and its body written once.
#[derive(Debug, Clone)]
pub struct ApiAnswer {
    body: Body,
    run_id: Option<u64>,
}

#[derive(Debug, Clone)]
enum Body {
    /// `head`: `{"results":[..],...,"commit_seq":..` without the closing brace; `profile`: the
    /// profile's JSON text when it was asked for (`null` when the run has none).
    Ok {
        head: String,
        profile: Option<String>,
    },
    Failed(Box<Problem>),
}

impl ApiAnswer {
    pub(crate) fn ok(head: String, profile: Option<String>) -> Self {
        Self {
            body: Body::Ok { head, profile },
            run_id: None,
        }
    }

    pub(crate) fn failed(problem: Problem) -> Self {
        Self {
            body: Body::Failed(Box::new(problem)),
            run_id: None,
        }
    }

    /// The HTTP status: `200`, or the failure's code's.
    pub fn status(&self) -> u16 {
        match &self.body {
            Body::Ok { .. } => 200,
            Body::Failed(problem) => problem.status(),
        }
    }

    /// Whether the run succeeded (status `200`).
    pub fn is_ok(&self) -> bool {
        matches!(self.body, Body::Ok { .. })
    }

    /// The failure's problem document, `None` for a success.
    pub fn problem(&self) -> Option<&Problem> {
        match &self.body {
            Body::Ok { .. } => None,
            Body::Failed(problem) => Some(problem),
        }
    }

    /// The media type of the body: `application/json`, or `application/problem+json` for a
    /// failure.
    pub fn content_type(&self) -> &'static str {
        match self.body {
            Body::Ok { .. } => "application/json",
            Body::Failed(_) => PROBLEM_CONTENT_TYPE,
        }
    }

    /// The answer echoing the request's `run_id` (a success's `run_id` member; a failure names
    /// its run by [`Self::with_instance`]).
    pub fn with_run_id(mut self, run_id: Option<u64>) -> Self {
        self.run_id = run_id;
        self
    }

    /// The answer with the failure's `instance` (the URI naming the run, such as
    /// `/api/v1/runs/<client>/<run_id>`); a success is unchanged.
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        if let Body::Failed(problem) = self.body {
            self.body = Body::Failed(Box::new(problem.with_instance(instance)));
        }
        self
    }

    /// The body's JSON text.
    pub fn into_body(self) -> String {
        match self.body {
            Body::Ok { mut head, profile } => {
                if let Some(id) = self.run_id {
                    head.push_str(",\"run_id\":");
                    head.push_str(&id.to_string());
                }
                if let Some(profile) = profile {
                    head.push_str(",\"profile\":");
                    head.push_str(&profile);
                }
                head.push('}');
                head
            }
            Body::Failed(problem) => problem.to_json_text(),
        }
    }

    /// The body as a JSON value (a copy; for tests and hosts that inspect it).
    pub fn to_value(&self) -> Value {
        serde_json::from_str(&self.clone().into_body()).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn refused(text: &str) -> Problem {
        QueryRequest::from_json_text(text).expect_err(text)
    }

    #[test]
    fn a_request_reads_every_key_and_refuses_unknown_ones_with_their_field() {
        let request = QueryRequest::from_json_text(
            r#"{"query": "RETURN 1", "params": {"a": 1}, "run_id": 7,
                "options": {"profile": true, "profile_types": ["memory"], "spelling": "camel",
                            "limit": 10, "timeout_ms": 500}}"#,
        )
        .expect("a request");
        assert_eq!(request.query, "RETURN 1");
        assert_eq!(request.params, json!({"a": 1}));
        assert_eq!(request.run_id, Some(7));
        assert_eq!(
            request.options,
            QueryOptions::new()
                .with_profile(true)
                .with_profile_types(vec!["memory".into()])
                .with_spelling(Spelling::Camel)
                .with_limit(Some(10))
                .with_timeout_ms(Some(500))
        );
        for (text, field) in [
            (r#"{"query": "x", "runId": 1}"#, "runId"),
            (r#"{"query": "x", "extra": null}"#, "extra"),
            (
                r#"{"query": "x", "options": {"max_rows": 1}}"#,
                "options.max_rows",
            ),
            (
                r#"{"query": "x", "options": {"offset": 1}}"#,
                "options.offset",
            ),
            (
                r#"{"query": "x", "options": {"profileTypes": []}}"#,
                "options.profileTypes",
            ),
        ] {
            let problem = refused(text);
            assert_eq!(problem.code(), codes::UNKNOWN_FIELD, "{text}");
            assert_eq!(problem.status(), 400);
            assert_eq!(problem.details(), Some(&json!({"field": field})), "{text}");
        }
        let saved = SavedQueryRequest::from_json_text(r#"{"name": "q", "query": "x"}"#)
            .expect_err("query is not a key of /query");
        assert_eq!(saved.details(), Some(&json!({"field": "query"})));
    }

    #[test]
    fn every_malformed_part_has_its_code() {
        for (text, code) in [
            ("{", codes::MALFORMED_JSON),
            ("[]", codes::INVALID_REQUEST_BODY),
            (r#"{"params": {}}"#, codes::INVALID_REQUEST_BODY),
            (r#"{"query": "  "}"#, codes::INVALID_REQUEST_BODY),
            (r#"{"query": 1}"#, codes::INVALID_REQUEST_BODY),
            (
                r#"{"query": "x", "params": [1]}"#,
                codes::INVALID_REQUEST_BODY,
            ),
            (
                r#"{"query": "x", "options": 1}"#,
                codes::INVALID_REQUEST_BODY,
            ),
            (
                r#"{"query": "x", "options": {"limit": -1}}"#,
                codes::INVALID_OPTION,
            ),
            (
                r#"{"query": "x", "options": {"profile": "yes"}}"#,
                codes::INVALID_OPTION,
            ),
            (
                r#"{"query": "x", "options": {"timeout_ms": 0}}"#,
                codes::INVALID_OPTION,
            ),
            (r#"{"query": "x", "run_id": "7"}"#, codes::INVALID_RUN_ID),
            (
                r#"{"query": "x", "run_id": 9007199254740992}"#,
                codes::INVALID_RUN_ID,
            ),
            (
                r#"{"query": "x", "params": {"a": 18446744073709551616}}"#,
                codes::INVALID_PARAMETER,
            ),
        ] {
            assert_eq!(refused(text).code(), code, "{text}");
        }
        // `null` is "not given" for every optional key.
        let request = QueryRequest::from_json_text(
            r#"{"query": "x", "params": null, "options": null, "run_id": null}"#,
        )
        .expect("nulls");
        assert_eq!(request, QueryRequest::new("x"));
    }

    #[test]
    fn the_option_keys_are_those_serde_reads() {
        for key in OPTION_KEYS {
            let mut map = Map::new();
            map.insert(key.to_string(), Value::Null);
            // Every listed key is a field (its `null` is refused for its type or taken as
            // absent, never as an unknown field).
            let err = serde_json::from_value::<QueryOptions>(Value::Object(map))
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(!err.contains("unknown field"), "{key}: {err}");
        }
    }

    #[test]
    fn an_answer_writes_its_run_id_and_profile_and_a_failure_its_instance() {
        let ok = ApiAnswer::ok("{\"results\":[1]".into(), Some("null".into())).with_run_id(Some(3));
        assert_eq!(ok.status(), 200);
        assert_eq!(ok.content_type(), "application/json");
        assert_eq!(
            ok.into_body(),
            r#"{"results":[1],"run_id":3,"profile":null}"#
        );
        let failed = ApiAnswer::failed(Problem::new(codes::TIMEOUT, "too slow"))
            .with_run_id(Some(3))
            .with_instance("/api/v1/runs/c/3");
        assert_eq!(failed.status(), 422);
        assert_eq!(failed.content_type(), PROBLEM_CONTENT_TYPE);
        let body = failed.to_value();
        assert_eq!(body["instance"], "/api/v1/runs/c/3");
        assert_eq!(body["code"], 6002);
        assert!(body.get("run_id").is_none(), "{body}");
    }
}
