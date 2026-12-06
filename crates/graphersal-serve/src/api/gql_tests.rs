//! Tests of `POST /api/v1/gql` at the boundary, without an HTTP library: a [`Context`] on a real
//! session thread (the `modern` sample), requests built as [`Request`] values and answered by
//! [`handle`]. Reads with parameters, writes that commit, failures that roll back, the `400`s of
//! a malformed body, the reading authorizer of a request the host marked read-only, the runtime
//! read-only toggle, the allow-list mode's `403`, the `profile` option and the run kind.

use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use graphersal::auth::AccessPolicy;
use graphersal::persist::{MemDir, Store, StoreOptions};
use graphersal::prelude::TraversalGraph;
use graphersal_session::queries::SavedQuerySelection;
use graphersal_session::{Session, SessionPresets};
use serde_json::{Value, json};

use crate::context::{Context, Runner, spawn_session};
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};
use crate::runs::{RunHandle, RunInfo, RunKind, RunObserver, Runs};
use crate::{OpenStore, ServedSource, handle, launch, open_store};

const HOST: &str = "127.0.0.1:8080";

fn check() -> HostCheck {
    HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/"))
}

/// A session thread with the `modern` sample.
fn modern() -> Runner {
    let (jobs, ()) = spawn_session(
        SessionPresets::new(),
        |session| {
            session
                .load_sample("modern")
                .map(|_| ())
                .map_err(|err| err.to_string())
        },
        None,
    )
    .expect("the session thread starts");
    Runner::Session(jobs)
}

fn context() -> Arc<Context> {
    Context::builder(modern(), check()).build()
}

fn post<'a>(url: &str, body: &'a [u8]) -> Request<'a> {
    Request::new(Method::Post, url, Cursor::new(body))
        .with_header("Host", HOST)
        .with_header("X-Graphersal-Client", "tab-1")
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()))
}

fn text(response: &Response) -> String {
    String::from_utf8_lossy(response.body()).into_owned()
}

fn body_json(response: &Response) -> Value {
    serde_json::from_slice(response.body()).expect("a JSON answer")
}

/// `POST /api/v1/gql` with `body`, answered.
fn gql_request(context: &Arc<Context>, body: &Value) -> Response {
    let body = body.to_string();
    handle(context, post("/api/v1/gql", body.as_bytes()))
}

/// `POST /api/v1/gql` with `body`: the answer of status 200.
fn gql(context: &Arc<Context>, body: Value) -> Value {
    let answer = gql_request(context, &body);
    assert_eq!(answer.status(), 200, "{}", text(&answer));
    body_json(&answer)
}

/// `POST /api/v1/gql` with `body`, answered with a problem document of `status`: the problem.
fn gql_failure(context: &Arc<Context>, body: Value, status: u16) -> Value {
    let answer = gql_request(context, &body);
    assert_eq!(answer.status(), status, "{body}: {}", text(&answer));
    let content_type = answer
        .headers()
        .iter()
        .find(|(name, _)| name == "Content-Type")
        .map(|(_, value)| value.as_str());
    assert_eq!(content_type, Some("application/problem+json"), "{body}");
    let problem = body_json(&answer);
    assert_eq!(problem["status"], status, "{problem}");
    problem
}

/// The number of `city` vertices, read over `POST /api/v1/gql`.
fn cities(context: &Arc<Context>) -> i64 {
    let answer = gql(
        context,
        json!({ "query": "MATCH (c:city) RETURN count(c) AS n" }),
    );
    answer["results"][0]["n"]
        .as_i64()
        .unwrap_or_else(|| panic!("a count: {answer}"))
}

/// The `changes` of a run that changed nothing.
fn unchanged() -> Value {
    json!({"data": false, "schema": false, "definitions": false})
}

/// The `counters` of an answer that committed nothing.
fn zero_counters() -> Value {
    json!({"vertices_created": 0, "vertices_deleted": 0, "edges_created": 0,
           "edges_deleted": 0, "properties_set": 0, "labels_changed": 0})
}

#[test]
fn a_read_with_parameters_answers_every_row_as_json() {
    let context = context();
    let answer = gql(
        &context,
        json!({
            "query": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name",
            "params": { "min": 30 },
        }),
    );
    assert_eq!(
        answer,
        json!({
            "results": [{"name": "josh"}, {"name": "peter"}],
            "columns": ["name"],
            "mutated": false,
            "changes": unchanged(),
            "counters": zero_counters(),
            "commit_seq": null,
        })
    );
    // Without parameters (absent or null) and with a string parameter.
    let all = gql(
        &context,
        json!({ "query": "MATCH (p:person) RETURN p.name" }),
    );
    assert_eq!(all["results"].as_array().map(Vec::len), Some(4), "{all}");
    let one = gql(
        &context,
        json!({
            "query": "MATCH (p:person {name: $name}) RETURN p.age AS age",
            "params": { "name": "marko" },
            "options": null,
        }),
    );
    assert_eq!(one["results"], json!([{"age": 29}]), "{one}");
    // A float stays a float, a list a list.
    let typed = gql(
        &context,
        json!({
            "query": "RETURN $f AS f, $xs AS xs",
            "params": { "f": 2.5, "xs": [1, "a"] },
        }),
    );
    assert_eq!(
        typed["results"],
        json!([{"f": 2.5, "xs": [1, "a"]}]),
        "{typed}"
    );
}

#[test]
fn a_write_commits_and_says_what_it_changed() {
    let context = context();
    assert_eq!(cities(&context), 0);
    let answer = gql(
        &context,
        json!({
            "query": "INSERT (:city {name: $name})",
            "params": { "name": "Rome" },
        }),
    );
    assert_eq!(answer["mutated"], true, "{answer}");
    assert_eq!(answer["changes"]["data"], true, "{answer}");
    assert_eq!(
        answer["columns"],
        json!([]),
        "a write without RETURN: {answer}"
    );
    assert_eq!(cities(&context), 1);
    // The change feed names the commit.
    let changes = handle(
        &context,
        Request::new(Method::Get, "/api/v1/changes", Cursor::new(&b""[..]))
            .with_header("Host", HOST),
    );
    assert!(
        body_json(&changes)["version"].as_u64().unwrap_or(0) > 0,
        "{}",
        text(&changes)
    );
}

#[test]
fn a_failing_query_rolls_its_writes_back_and_answers_its_problem() {
    let context = context();
    // The INSERT runs, then the division fails: nothing of the run is kept.
    let answer = gql_failure(
        &context,
        json!({ "query": "INSERT (c:city {name: 'Oslo'}) WITH c RETURN 1 / 0 AS x" }),
        422,
    );
    assert_eq!(answer["code"], 3007, "{answer}");
    assert!(answer.get("mutated").is_none(), "nothing kept: {answer}");
    assert!(answer["detail"].is_string(), "{answer}");
    assert_eq!(cities(&context), 0);
}

#[test]
fn a_syntax_error_answers_the_message_with_help() {
    let context = context();
    let answer = gql_failure(
        &context,
        json!({ "query": "MATCH (p:person RETURN p" }),
        400,
    );
    assert_eq!(answer["code"], 1001, "{answer}");
    let message = answer["detail"].as_str().unwrap_or_default();
    assert!(message.contains("GQL syntax error"), "{answer}");
    let help = answer["help"].as_str().unwrap_or_default();
    assert!(help.contains("MATCH"), "{answer}");
}

#[test]
fn a_parameter_the_query_reads_but_the_request_lacks_fails_the_query() {
    let context = context();
    let answer = gql_failure(
        &context,
        json!({ "query": "MATCH (p:person) WHERE p.age > $min RETURN p.name", "params": {} }),
        400,
    );
    let message = answer["detail"].as_str().unwrap_or_default();
    assert!(message.contains("$min"), "{answer}");
}

#[test]
fn a_malformed_body_is_a_400() {
    let context = context();
    for (body, expected, code) in [
        (json!({}), "\"query\" is required", 5),
        (json!({ "query": "" }), "\"query\" is required", 5),
        (json!({ "query": 5 }), "\"query\" is required", 5),
        (
            json!({ "query": "RETURN 1", "params": [1] }),
            "\"params\" is a JSON object",
            5,
        ),
        (
            json!({ "query": "RETURN 1", "params": "x" }),
            "\"params\" is a JSON object",
            5,
        ),
        (
            json!({ "query": "RETURN 1", "options": { "nope": true } }),
            "unknown field \"options.nope\"",
            4,
        ),
        (
            json!({ "query": "RETURN 1", "options": { "limit": "x" } }),
            "invalid options",
            1030,
        ),
        (json!({ "query": "RETURN 1", "run_id": "" }), "run_id", 1041),
        (
            json!({ "query": "RETURN 1", "runId": 1 }),
            "unknown field \"runId\"",
            4,
        ),
    ] {
        let answer = gql_request(&context, &body);
        assert_eq!(answer.status(), 400, "{body}: {}", text(&answer));
        let problem = body_json(&answer);
        let error = problem["detail"].as_str().unwrap_or_default().to_string();
        assert!(error.contains(expected), "{body}: {error}");
        assert_eq!(problem["code"], code, "{body}: {problem}");
    }
    let not_json = handle(&context, post("/api/v1/gql", b"MATCH (n) RETURN n"));
    assert_eq!(not_json.status(), 400, "{}", text(&not_json));
    // GET is no method of the endpoint.
    let get = handle(
        &context,
        Request::new(Method::Get, "/api/v1/gql", Cursor::new(&b""[..])).with_header("Host", HOST),
    );
    assert_eq!(get.status(), 405, "{}", text(&get));
}

#[test]
fn a_request_marked_read_only_reads_and_its_writes_are_denied() {
    let context = context();
    let body = json!({ "query": "INSERT (:city {name: 'Rome'})" }).to_string();
    let mut marked = post("/api/v1/gql", body.as_bytes());
    marked.mark_read_only();
    let answer = handle(&context, marked);
    assert_eq!(answer.status(), 403, "{}", text(&answer));
    let answer = body_json(&answer);
    assert_eq!(answer["code"], 2004, "{answer}");
    assert!(answer.get("mutated").is_none(), "{answer}");
    let message = answer["detail"].as_str().unwrap_or_default();
    assert!(message.contains("denied"), "{answer}");
    assert_eq!(cities(&context), 0);
    // A read on a marked request is answered.
    let read = json!({ "query": "MATCH (p:person) RETURN count(p) AS n" }).to_string();
    let mut marked = post("/api/v1/gql", read.as_bytes());
    marked.mark_read_only();
    let answer = body_json(&handle(&context, marked));
    assert_eq!(answer["results"], json!([{"n": 4}]), "{answer}");
}

/// A context serving a Store in memory with the modern sample, with the runtime read-only
/// toggle.
fn toggled_store_context(name: &str) -> Arc<Context> {
    let dir = MemDir::named(name);
    Store::create_with(
        &dir,
        TraversalGraph::tinkerpop_modern(),
        StoreOptions::new(),
    )
    .expect("the store is created")
    .close()
    .expect("the store closes");
    let store = open_store(&dir, OpenStore::new())
        .expect("the store opens")
        .store;
    let (launched, ()) = launch(
        ServedSource::Store(store),
        SessionPresets::new(),
        |_: &mut Session| Ok::<_, String>(()),
        None,
    )
    .expect("the launch");
    launched
        .context_builder(check())
        .runtime_read_only(None)
        .build()
}

#[test]
fn the_servers_read_only_mode_refuses_a_write_and_answers_reads() {
    let context = toggled_store_context("gql-read-only");
    context.set_read_only(true).expect("read-only turns on");
    let answer = gql_failure(
        &context,
        json!({ "query": "INSERT (:city {name: 'Rome'})" }),
        409,
    );
    assert_eq!(answer["code"], 7003, "{answer}");
    assert!(answer.get("mutated").is_none(), "{answer}");
    let message = answer["detail"].as_str().unwrap_or_default();
    assert!(message.contains(crate::READ_ONLY_HEADLINE), "{answer}");
    assert_eq!(cities(&context), 0);
    context.set_read_only(false).expect("read-only turns off");
    let written = gql(
        &context,
        json!({ "query": "INSERT (:city {name: 'Rome'})" }),
    );
    assert_eq!(written["mutated"], true, "{written}");
    assert_eq!(cities(&context), 1);
}

#[test]
fn the_allow_list_mode_does_not_offer_it() {
    let context = Context::builder(modern(), check())
        .api_allow_list(SavedQuerySelection::all(), AccessPolicy::read_only())
        .build();
    let answer = gql_request(&context, &json!({ "query": "MATCH (p) RETURN p" }));
    assert_eq!(answer.status(), 403, "{}", text(&answer));
    let error = body_json(&answer)["detail"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(error.contains("POST /api/v1/gql is not offered"), "{error}");
}

#[test]
fn the_profile_option_adds_the_metrics() {
    let context = context();
    let answer = gql(
        &context,
        json!({
            "query": "MATCH (p:person) RETURN p.name AS name",
            "options": { "profile": true },
        }),
    );
    assert_eq!(answer["results"].as_array().map(Vec::len), Some(4));
    let metrics = answer["profile"]["metrics"]
        .as_array()
        .unwrap_or_else(|| panic!("the metrics: {answer}"));
    assert!(!metrics.is_empty(), "{answer}");
    // The memory section with `profile_types`, the camelCase spelling with `spelling`.
    let memory = gql(
        &context,
        json!({
            "query": "MATCH (p:person) RETURN p.name AS name",
            "options": { "profile": true, "profile_types": ["memory"] },
        }),
    );
    assert!(
        memory["profile"]["metrics"][0]["memory"].is_object(),
        "{memory}"
    );
    // Without the option, no `profile` field (the answer of `POST /api/v1/query`).
    let plain = gql(&context, json!({ "query": "MATCH (p:person) RETURN p" }));
    assert!(plain.get("profile").is_none(), "{plain}");
    // A failing query with the option: the field is there (null or the partial metrics).
    let failed = gql_failure(
        &context,
        json!({ "query": "MATCH (p:person RETURN p", "options": { "profile": true } }),
        400,
    );
    assert!(failed.get("profile").is_some(), "{failed}");
}

/// Records every run's kind and text.
#[derive(Default)]
struct Recorder(Mutex<Vec<RunInfo>>);

impl RunObserver for Recorder {
    fn run_started(&self, run: &RunInfo, _handle: RunHandle) {
        self.0.lock().expect("the recorder").push(run.clone());
    }

    fn run_ended(&self, _run: &RunInfo, _duration: Duration) {}
}

#[test]
fn a_run_is_registered_as_a_gql_run_with_its_call_text() {
    let recorder = Arc::new(Recorder::default());
    let context = Context::builder(modern(), check())
        .runs(Arc::new(Runs::with_observer(recorder.clone())))
        .build();
    let answer = gql(
        &context,
        json!({
            "query": "MATCH (p:person) WHERE p.age > $min RETURN p.name",
            "params": { "min": 30 },
            "run_id": 1,
        }),
    );
    assert_eq!(answer["run_id"], 1, "{answer}");
    let runs = recorder.0.lock().expect("the recorder").clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].kind(), RunKind::Gql);
    assert_eq!(RunKind::Gql.name(), "gql");
    assert_eq!(runs[0].alias(), Some("1"));
    assert_eq!(
        runs[0].text(),
        Some("g.gql(\"MATCH (p:person) WHERE p.age > $min RETURN p.name\", #{min: 30})")
    );
}
