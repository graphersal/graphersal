//! Tests of `POST /api/v1/gremlin` (perf wave 3 S2) at the boundary, without an HTTP library: a
//! [`Context`] on a real session thread (the `modern` sample), requests built as [`Request`]
//! values and answered by [`handle`]. Parameters of every JSON type bound as script variables, a
//! value written as code staying data, writes that commit and feed the change feed, failures
//! that roll back, the `400`s of a malformed body, the reading authorizer of a request the host
//! marked read-only, the runtime read-only toggle, the playground authorizer's denial, the
//! allow-list mode (as `POST /api/v1/gql`: not offered), the `profile` option, the script limits,
//! the run registry and cancellation, the removed alias `/api/gremlin`, and the cache of
//! compiled scripts on the session thread.

use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use graphersal::auth::AccessPolicy;
use graphersal::persist::{MemDir, Store, StoreOptions};
use graphersal::prelude::TraversalGraph;
use graphersal::script::ScriptLimits;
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

/// A session thread with the `modern` sample under `presets`.
fn modern_with(presets: SessionPresets) -> Runner {
    let (jobs, ()) = spawn_session(
        presets,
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
    Context::builder(modern_with(SessionPresets::new()), check()).build()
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

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// `POST /api/v1/gremlin` with `body`, answered.
fn gremlin_request(context: &Arc<Context>, body: &Value) -> Response {
    let body = body.to_string();
    handle(context, post("/api/v1/gremlin", body.as_bytes()))
}

/// `POST /api/v1/gremlin` with `body`: the answer of status 200, with the headers of every JSON
/// answer.
fn gremlin(context: &Arc<Context>, body: Value) -> Value {
    let answer = gremlin_request(context, &body);
    assert_eq!(answer.status(), 200, "{}", text(&answer));
    assert_eq!(
        header(&answer, "Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(header(&answer, "Cache-Control"), Some("no-store"));
    assert_eq!(header(&answer, "Deprecation"), None);
    body_json(&answer)
}

/// `POST /api/v1/gremlin` with `body`, answered with a problem document of `status` (and its
/// headers): the problem.
fn gremlin_failure(context: &Arc<Context>, body: Value, status: u16) -> Value {
    let answer = gremlin_request(context, &body);
    assert_eq!(answer.status(), status, "{body}: {}", text(&answer));
    assert_eq!(
        header(&answer, "Content-Type"),
        Some("application/problem+json")
    );
    assert_eq!(header(&answer, "Cache-Control"), Some("no-store"));
    let problem = body_json(&answer);
    assert_eq!(problem["status"], status, "{problem}");
    problem
}

/// The number of `city` vertices, read over `POST /api/v1/gremlin`.
fn cities(context: &Arc<Context>) -> i64 {
    let answer = gremlin(
        context,
        json!({ "query": "g.v().has_label(l).count()", "params": {"l": "city"} }),
    );
    answer["results"][0]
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

/// The `counters` of an answer that created one vertex.
fn one_vertex_created() -> Value {
    json!({"vertices_created": 1, "vertices_deleted": 0, "edges_created": 0,
           "edges_deleted": 0, "properties_set": 0, "labels_changed": 0})
}

#[test]
fn a_read_with_parameters_answers_every_row_as_json() {
    let context = context();
    let answer = gremlin(
        &context,
        json!({
            "query": "g.V().has(\"person\", \"name\", who).values(\"age\")",
            "params": { "who": "marko" },
        }),
    );
    assert_eq!(
        answer,
        json!({"results": [29], "mutated": false, "changes": unchanged(),
               "counters": zero_counters(), "commit_seq": null})
    );
    // Rows of elements, maps and a computed value; no parameters (absent or null).
    let people = gremlin(
        &context,
        json!({ "query": "g.v().has(\"age\", P.gt(min)).order().by(\"name\")",
                "params": { "min": 30 } }),
    );
    let names: Vec<&Value> = people["results"]
        .as_array()
        .unwrap_or_else(|| panic!("rows: {people}"))
        .iter()
        .map(|vertex| &vertex["properties"]["name"])
        .collect();
    assert_eq!(names.len(), 2, "{people}");
    let maps = gremlin(
        &context,
        json!({ "query": "g.v().has_label(\"software\").value_map(\"name\").order().by(__.select(\"name\"))" }),
    );
    assert!(maps["results"].is_array(), "{maps}");
    assert!(maps.get("columns").is_none(), "GQL only: {maps}");
    for params in [Value::Null, json!({})] {
        let computed = gremlin(
            &context,
            json!({ "query": "#{n: g.v().count().next(), list: [1, \"a\"]}", "params": params }),
        );
        assert_eq!(computed["results"], json!([{"n": 6, "list": [1, "a"]}]));
    }
}

#[test]
fn every_json_parameter_type_comes_back_as_it_was_sent() {
    let context = context();
    let params = json!({
        "nothing": null, "yes": true, "no": false, "int": -42, "lo": i64::MIN, "hi": i64::MAX,
        "float": 2.5, "whole": 2.0, "text": "quote \" and \\ and\nline \u{1} Grüße 🙂",
        "date": "2024-03-02", "uuid": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e",
        "list": [1, "a", null, [2.5]], "empty": [], "map": {"y": 1, "x": "two"},
        "nested": {"a": [1, {"b": [null, true, "c"]}], "d": {}},
    });
    let answer = gremlin(
        &context,
        json!({
            "query": "[nothing, yes, no, int, lo, hi, float, whole, text, date, uuid, list, \
                      empty, map, nested, params]",
            "params": params.clone(),
        }),
    );
    let order = [
        "nothing", "yes", "no", "int", "lo", "hi", "float", "whole", "text", "date", "uuid",
        "list", "empty", "map", "nested",
    ];
    // The int64 bounds come back exact, in the typed encoding's `g:Int64`.
    let mut sent = params.clone();
    sent["lo"] = json!({"@type": "g:Int64", "@value": i64::MIN.to_string()});
    sent["hi"] = json!({"@type": "g:Int64", "@value": i64::MAX.to_string()});
    let mut expected: Vec<Value> = order.iter().map(|name| sent[name].clone()).collect();
    expected.push(sent);
    assert_eq!(answer["results"], Value::Array(expected), "{answer}");
    // The script types: an integer, a float, a string that looks like a date stays a string.
    let typed = gremlin(
        &context,
        json!({
            "query": "[type_of(int), type_of(float), type_of(whole), type_of(date), \
                      type_of(uuid), type_of(map)]",
            "params": params,
        }),
    );
    assert_eq!(
        typed["results"],
        json!(["i64", "f64", "f64", "string", "string", "map"]),
        "{typed}"
    );
}

#[test]
fn a_value_written_as_code_stays_data() {
    let context = context();
    for attempt in [
        "\"); g.v().drop(); //",
        "\"); g.v().drop().iterate(); \"",
        "`${g.v().drop().iterate()}`",
        "'); g.V().drop().iterate(); //",
        "#{a: g.v().drop().iterate()}",
    ] {
        let answer = gremlin(
            &context,
            json!({
                "query": "[x, g.v().has(\"name\", x).count().next()]",
                "params": { "x": attempt },
            }),
        );
        assert_eq!(
            answer,
            json!({"results": [attempt, 0], "mutated": false,
                   "changes": unchanged(), "counters": zero_counters(), "commit_seq": null}),
            "{attempt}"
        );
        let count = gremlin(&context, json!({ "query": "g.v().count()" }));
        assert_eq!(count["results"], json!([6]), "{attempt}");
    }
}

#[test]
fn a_write_commits_feeds_the_changes_and_a_failure_rolls_back() {
    let context = context();
    let version = |context: &Arc<Context>| {
        let response = handle(
            context,
            Request::new(Method::Get, "/api/v1/changes", Cursor::new(&b""[..]))
                .with_header("Host", HOST),
        );
        body_json(&response)["version"].as_u64().expect("a version")
    };
    let before = version(&context);
    let answer = gremlin(
        &context,
        json!({
            "query": "g.add_v(\"city\").property(\"name\", n).values(\"name\")",
            "params": { "n": "Rome" },
        }),
    );
    assert!(answer["commit_seq"].is_u64(), "{answer}");
    assert_eq!(
        answer,
        json!({"results": ["Rome"], "mutated": true,
               "changes": {"data": true, "schema": false, "definitions": false},
               "counters": one_vertex_created(), "commit_seq": answer["commit_seq"]})
    );
    assert!(version(&context) > before);
    assert_eq!(cities(&context), 1);
    // A failing text: its problem, its earlier writes rolled back, the feed unchanged.
    let before = version(&context);
    let failed = gremlin_failure(
        &context,
        json!({
            "query": "g.add_v(\"city\").property(\"name\", n).next(); n / 0",
            "params": { "n": 1 },
        }),
        422,
    );
    assert!(failed.get("mutated").is_none(), "{failed}");
    assert!(failed["detail"].is_string(), "{failed}");
    assert_eq!(cities(&context), 1);
    assert_eq!(version(&context), before);
}

#[test]
fn parse_and_runtime_errors_answer_their_problem() {
    let context = context();
    let syntax = gremlin_failure(&context, json!({ "query": "g.v(." }), 400);
    assert_eq!(syntax["code"], 1001, "{syntax}");
    assert_eq!(
        syntax["detail"], "Syntax error: Unexpected '.' (line 1, position 5)",
        "{syntax}"
    );
    assert_eq!(
        syntax["details"]["position"],
        json!({"line": 1, "column": 5}),
        "{syntax}"
    );
    let missing = gremlin_request(&context, &json!({ "query": "g.v().has(\"name\", who)" }));
    let missing_status = missing.status();
    let missing = body_json(&missing);
    assert_eq!(missing_status, missing["status"], "{missing}");
    assert!(missing_status >= 400, "{missing}");
    assert!(
        missing["detail"]
            .as_str()
            .is_some_and(|m| m.contains("who")),
        "{missing}"
    );
    let reserved = gremlin_failure(&context, json!({ "query": "1", "params": {"g": 1} }), 400);
    assert!(
        reserved["detail"]
            .as_str()
            .is_some_and(|m| m.contains("reserved")),
        "{reserved}"
    );
}

#[test]
fn a_malformed_body_is_a_400() {
    let context = context();
    for (body, expected, code) in [
        (json!({}), "\"query\" is required", 5),
        (json!({ "query": "" }), "\"query\" is required", 5),
        (json!({ "query": "  " }), "\"query\" is required", 5),
        (json!({ "query": 5 }), "\"query\" is required", 5),
        (json!({ "script": "g.v()" }), "unknown field \"script\"", 4),
        (
            json!({ "query": "1", "params": [1] }),
            "\"params\" is a JSON object",
            5,
        ),
        (
            json!({ "query": "1", "params": "x" }),
            "\"params\" is a JSON object",
            5,
        ),
        (
            json!({ "query": "1", "options": { "nope": true } }),
            "unknown field \"options.nope\"",
            4,
        ),
        (
            json!({ "query": "1", "options": { "max_rows": 5 } }),
            "unknown field \"options.max_rows\"",
            4,
        ),
        (json!({ "query": "1", "run_id": "" }), "run_id", 1041),
        (
            json!({ "query": "1", "runId": 1 }),
            "unknown field \"runId\"",
            4,
        ),
    ] {
        let answer = gremlin_request(&context, &body);
        assert_eq!(answer.status(), 400, "{body}: {}", text(&answer));
        let problem = body_json(&answer);
        let error = problem["detail"].as_str().unwrap_or_default().to_string();
        assert!(error.contains(expected), "{body}: {error}");
        assert_eq!(problem["code"], code, "{body}: {problem}");
    }
    let not_json = handle(&context, post("/api/v1/gremlin", b"g.v()"));
    assert_eq!(not_json.status(), 400, "{}", text(&not_json));
    let get = handle(
        &context,
        Request::new(Method::Get, "/api/v1/gremlin", Cursor::new(&b""[..]))
            .with_header("Host", HOST),
    );
    assert_eq!(get.status(), 405, "{}", text(&get));
    // A UI path does not serve it.
    let misplaced = handle(&context, post("/api/ui/gremlin", br#"{"query": "1"}"#));
    assert_eq!(misplaced.status(), 404, "{}", text(&misplaced));
    assert!(text(&misplaced).contains("/api/v1/gremlin"));
}

#[test]
fn the_removed_unversioned_alias_names_the_versioned_path() {
    let context = context();
    let alias = handle(&context, post("/api/gremlin", br#"{"query": "1"}"#));
    assert_eq!(alias.status(), 404, "{}", text(&alias));
    assert!(text(&alias).contains("/api/v1/gremlin"), "{}", text(&alias));
    assert_eq!(body_json(&alias)["code"], 9);
    assert_eq!(header(&alias, "Deprecation"), None);
    assert_eq!(header(&alias, "Link"), None);
}

#[test]
fn a_request_marked_read_only_reads_and_its_writes_are_denied() {
    let context = context();
    let body = json!({ "query": "g.add_v(\"city\").property(\"name\", n)",
                       "params": {"n": "Rome"} })
    .to_string();
    let mut marked = post("/api/v1/gremlin", body.as_bytes());
    marked.mark_read_only();
    let answer = handle(&context, marked);
    assert_eq!(answer.status(), 403, "{}", text(&answer));
    let answer = body_json(&answer);
    // 2004 permission_denied: the title says it.
    assert_eq!(answer["code"], 2004, "{answer}");
    assert_eq!(answer["title"], "Permission denied", "{answer}");
    assert!(answer.get("mutated").is_none(), "{answer}");
    assert_eq!(cities(&context), 0);
    let read =
        json!({ "query": "g.v().has_label(l).count()", "params": {"l": "person"} }).to_string();
    let mut marked = post("/api/v1/gremlin", read.as_bytes());
    marked.mark_read_only();
    let answer = body_json(&handle(&context, marked));
    assert_eq!(answer["results"], json!([4]), "{answer}");
}

#[test]
fn the_playground_authorizer_denies_files() {
    let context = context();
    let path = std::env::temp_dir().join("graphersal-s2-gremlin-denied.json");
    let answer = gremlin_failure(
        &context,
        json!({ "query": "g.export_graphson(p)", "params": {"p": path.display().to_string()} }),
        403,
    );
    assert_eq!(answer["code"], 2004, "{answer}");
    assert!(!path.exists());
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
    let context = toggled_store_context("gremlin-read-only");
    context.set_read_only(true).expect("read-only turns on");
    let write = json!({ "query": "g.add_v(\"city\").property(\"name\", n)",
                        "params": {"n": "Rome"} });
    let answer = gremlin_failure(&context, write.clone(), 409);
    assert_eq!(answer["code"], 7003, "{answer}");
    assert!(answer.get("mutated").is_none(), "{answer}");
    let message = answer["detail"].as_str().unwrap_or_default();
    assert!(message.contains(crate::READ_ONLY_HEADLINE), "{answer}");
    assert_eq!(cities(&context), 0);
    context.set_read_only(false).expect("read-only turns off");
    let written = gremlin(&context, write);
    assert_eq!(written["mutated"], true, "{written}");
    assert_eq!(cities(&context), 1);
}

#[test]
fn the_allow_list_mode_does_not_offer_it_as_it_does_not_offer_gql() {
    let context = Context::builder(modern_with(SessionPresets::new()), check())
        .api_allow_list(SavedQuerySelection::all(), AccessPolicy::read_only())
        .build();
    for (path, gql) in [
        ("/api/v1/gremlin", "/api/v1/gql"),
        ("/api/gremlin", "/api/gql"),
        ("/api/ui/gremlin", "/api/ui/gql"),
    ] {
        let answer = handle(&context, post(path, br#"{"query": "g.v().count()"}"#));
        let refused = handle(&context, post(gql, br#"{"query": "MATCH (p) RETURN p"}"#));
        assert_eq!(answer.status(), 403, "{}", text(&answer));
        assert_eq!(refused.status(), 403, "{}", text(&refused));
        let error = body_json(&answer)["detail"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            error.contains(&format!("POST {path} is not offered")),
            "{error}"
        );
        assert_eq!(
            error.replace(path, "<path>"),
            body_json(&refused)["detail"]
                .as_str()
                .unwrap_or_default()
                .replace(gql, "<path>")
        );
    }
}

#[test]
fn the_profile_option_adds_the_metrics_of_a_returned_traversal() {
    let context = context();
    let answer = gremlin(
        &context,
        json!({
            "query": "g.v().has(\"age\", P.gt(min)).values(\"name\")",
            "params": {"min": 20},
            "options": { "profile": true },
        }),
    );
    assert_eq!(answer["results"].as_array().map(Vec::len), Some(4));
    let metrics = answer["profile"]["metrics"]
        .as_array()
        .unwrap_or_else(|| panic!("the metrics: {answer}"));
    assert!(!metrics.is_empty(), "{answer}");
    let memory = gremlin(
        &context,
        json!({
            "query": "g.v().has(\"age\", P.gt(min)).values(\"name\")",
            "params": {"min": 20},
            "options": { "profile": true, "profile_types": ["memory"] },
        }),
    );
    assert!(
        memory["profile"]["metrics"][0]["memory"].is_object(),
        "{memory}"
    );
    // A computed value: `profile` null; without the option: no `profile` field.
    let listed = gremlin(
        &context,
        json!({ "query": "g.v().values(\"name\").to_list()", "options": { "profile": true } }),
    );
    assert_eq!(listed["profile"], Value::Null, "{listed}");
    let plain = gremlin(&context, json!({ "query": "g.v().count()" }));
    assert!(plain.get("profile").is_none(), "{plain}");
    let failed = gremlin_failure(
        &context,
        json!({ "query": "g.v(.", "options": { "profile": true } }),
        400,
    );
    assert!(failed.get("profile").is_some(), "{failed}");
}

#[test]
fn the_script_limits_bound_the_text() {
    let context = Context::builder(
        modern_with(
            SessionPresets::new().with_limits(
                ScriptLimits::default()
                    .with_max_operations(1_000)
                    .with_max_array_size(3),
            ),
        ),
        check(),
    )
    .build();
    let looped = gremlin_failure(
        &context,
        json!({ "query": "let n = 0; loop { n += step; }", "params": {"step": 1} }),
        422,
    );
    assert_eq!(looped["code"], 6004, "{looped}");
    let too_long = gremlin_failure(
        &context,
        json!({ "query": "x", "params": {"x": [1, 2, 3, 4]} }),
        422,
    );
    assert!(
        too_long["detail"]
            .as_str()
            .is_some_and(|m| m.contains("script.max_array_size")),
        "{too_long}"
    );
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
fn a_run_is_registered_as_a_query_run_named_by_its_text() {
    let recorder = Arc::new(Recorder::default());
    let context = Context::builder(modern_with(SessionPresets::new()), check())
        .runs(Arc::new(Runs::with_observer(recorder.clone())))
        .build();
    let query = "g.v().has(\"age\", P.gt(min)).values(\"name\")";
    let answer = gremlin(
        &context,
        json!({ "query": query, "params": { "min": 30 }, "run_id": 1 }),
    );
    assert_eq!(answer["run_id"], 1, "{answer}");
    let runs = recorder.0.lock().expect("the recorder").clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].kind(), RunKind::Query);
    assert_eq!(runs[0].alias(), Some("1"));
    assert_eq!(runs[0].text(), Some(query));
}

/// Waits until `runs` holds `n` runs: the test follows the server, not the clock.
fn wait_for_runs(runs: &Runs, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while runs.len() != n {
        assert!(Instant::now() < deadline, "the runs never reached {n}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_running_text_is_stopped_by_its_run_id() {
    let runs = Arc::new(Runs::default());
    let context = Context::builder(modern_with(SessionPresets::new()), check())
        .runs(runs.clone())
        .build();
    let body = json!({
        "query": "g.inject(1).repeat(__.identity()).times(n).count()",
        "params": {"n": 100_000_000_i64},
        "run_id": 1,
    })
    .to_string();
    let running = {
        let context = context.clone();
        std::thread::spawn(move || handle(&context, post("/api/v1/gremlin", body.as_bytes())))
    };
    wait_for_runs(&runs, 1);
    let cancel = handle(&context, post("/api/v1/cancel", br#"{"run_id": 1}"#));
    assert_eq!(body_json(&cancel)["cancelled"], true, "{}", text(&cancel));
    let answer = running.join().expect("the request thread");
    assert_eq!(answer.status(), 409);
    let answer = body_json(&answer);
    assert_eq!(answer["code"], 6001, "{answer}");
    // The problem names the run: the client's id and its run id.
    assert_eq!(answer["instance"], "/api/v1/runs/tab-1/1", "{answer}");
    assert!(
        answer["detail"]
            .to_string()
            .to_lowercase()
            .contains("cancel"),
        "{answer}"
    );
    wait_for_runs(&runs, 0);
}

/// Counts the lookups of the cache of compiled scripts (its `trace` event) on the thread whose
/// default subscriber it is.
struct CacheEvents(Arc<[AtomicU64; 2]>);

struct Hit(Option<bool>);

impl tracing::field::Visit for Hit {
    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if field.name() == "hit" {
            self.0 = Some(value);
        }
    }

    fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
}

impl tracing::Subscriber for CacheEvents {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "graphersal::script::ast_cache"
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut hit = Hit(None);
        event.record(&mut hit);
        if let Some(hit) = hit.0 {
            self.0[usize::from(!hit)].fetch_add(1, Ordering::SeqCst);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[test]
fn a_text_sent_again_with_other_values_hits_the_cache_of_the_session_thread() {
    let context = context();
    let counts: Arc<[AtomicU64; 2]> = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
    // A second live dispatcher: with only one registered, tracing computes a callsite's interest
    // from the default of the thread that hits it first (another test's thread: none).
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    // The counter becomes the session thread's default subscriber for the thread's life.
    let events = CacheEvents(counts.clone());
    context
        .call(move |_| std::mem::forget(tracing::subscriber::set_default(events)))
        .expect("the job runs");
    let read = || {
        [
            counts[0].load(Ordering::SeqCst),
            counts[1].load(Ordering::SeqCst),
        ]
    };
    let query = "g.V().has(\"person\", \"name\", who).values(\"age\")";
    let mut ages = Vec::new();
    for who in ["marko", "vadas", "josh"] {
        let answer = gremlin(
            &context,
            json!({ "query": query, "params": { "who": who } }),
        );
        ages.push(answer["results"][0].clone());
    }
    assert_eq!(ages, [json!(29), json!(27), json!(32)]);
    // `[hits, misses]`: the first call compiled the text, the next two found it.
    assert_eq!(read(), [2, 1]);
    // A second call of the same endpoint on the same thread.
    let body = json!({ "query": query, "params": { "who": "peter" } }).to_string();
    let alias = body_json(&handle(&context, post("/api/v1/gremlin", body.as_bytes())));
    assert_eq!(alias["results"], json!([35]));
    assert_eq!(read(), [3, 1]);
}
