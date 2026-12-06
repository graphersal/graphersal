//! Tests of the client path of the public data API at the boundary (`POST /api/v1/gql` and a
//! saved query written in GQL through `POST /api/v1/query`, graphersal-session `client.rs`),
//! without an HTTP library: a [`Context`] on a real session thread (the `modern` sample plus GQL
//! saved queries), requests built as [`Request`] values and answered by [`handle`]. Every JSON
//! parameter type round-trips, rows carry elements, paths and maps, the answer is JSON text with
//! the headers of every JSON answer, a GQL saved query takes its arguments and writes, and the
//! allow-list mode keeps its rules for it.

use std::io::Cursor;
use std::sync::Arc;

use graphersal::auth::{AccessPolicy, ActionKind, ResourceKind};
use graphersal_session::queries::SavedQuerySelection;
use graphersal_session::{RunOptions, SessionPresets};
use serde_json::{Value, json};

use crate::context::{Context, ContextBuilder, Runner, spawn_session};
use crate::handle;
use crate::host_check::{Exposure, HostCheck};
use crate::http::{Method, Request, Response};

const HOST: &str = "127.0.0.1:8080";

/// The saved queries of the tests: `gql/older` reads (a parameter with a default), `gql/add`
/// writes, `rhai/names` is written in Rhai.
const QUERIES: &str = r#"
g.define_query(#{name: "older", folder: "gql", language: "gql",
    params: #{min: #{schema: #{type: "integer"}, default: 30}},
    body: "MATCH (p:person) WHERE p.age > $min RETURN p ORDER BY p.name"});
g.define_query(#{name: "add", folder: "gql", language: "gql", params: #{name: "string"},
    body: "INSERT (c:city {name: $name}) RETURN c.name AS name"});
g.define_query(#{name: "names", folder: "rhai",
    body: "fn names() { g.v().has_label(\"person\").values(\"name\").order() }"});
0
"#;

fn runner() -> Runner {
    let (jobs, ()) = spawn_session(
        SessionPresets::new(),
        |session| {
            session
                .load_sample("modern")
                .map_err(|err| err.to_string())?;
            let answer: Value =
                serde_json::from_str(&session.execute(QUERIES, &RunOptions::default()))
                    .map_err(|err| err.to_string())?;
            if answer["ok"] == true {
                Ok(())
            } else {
                Err(format!("the saved queries are not defined: {answer}"))
            }
        },
        None,
    )
    .expect("the session thread starts");
    Runner::Session(jobs)
}

fn builder() -> ContextBuilder {
    Context::builder(
        runner(),
        HostCheck::new(Exposure::Loopback, 8080, &format!("http://{HOST}/")),
    )
}

fn post(context: &Arc<Context>, url: &str, body: &Value) -> Response {
    let body = body.to_string();
    let request = Request::new(Method::Post, url, Cursor::new(body.as_bytes()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()));
    handle(context, request)
}

/// The JSON answer of status 200, checked for the headers of every JSON answer.
fn answer(response: &Response) -> Value {
    let text = String::from_utf8_lossy(response.body()).into_owned();
    assert_eq!(response.status(), 200, "{text}");
    let header = |name: &str| {
        response
            .headers()
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(
        header("Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(header("Cache-Control"), Some("no-store"));
    assert_eq!(header("X-Content-Type-Options"), Some("nosniff"));
    serde_json::from_str(&text).expect("a JSON answer")
}

/// The problem document of a failed run, checked for its status and media type.
fn problem(response: &Response, status: u16) -> Value {
    let text = String::from_utf8_lossy(response.body()).into_owned();
    assert_eq!(response.status(), status, "{text}");
    let content_type = response
        .headers()
        .iter()
        .find(|(key, _)| key == "Content-Type")
        .map(|(_, value)| value.as_str());
    assert_eq!(content_type, Some("application/problem+json"), "{text}");
    let problem: Value = serde_json::from_str(&text).expect("a JSON answer");
    assert_eq!(problem["status"], status, "{problem}");
    assert!(problem.get("ok").is_none(), "{problem}");
    problem
}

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
fn every_json_parameter_type_comes_back_as_it_was_sent() {
    let context = builder().build();
    let nested = json!({"a": [1, {"b": [null, true, "c"]}], "d": {}});
    let params = json!({
        "null": null, "yes": true, "no": false, "int": -42, "big": i64::MAX, "float": 2.5,
        "whole": 2.0, "text": "quote \" and \\ and\nline", "list": [1, "a", null, [2.5]],
        "empty": [], "map": {"y": 1, "x": "two"}, "nested": nested,
    });
    let query = "RETURN $null AS null_, $yes AS yes, $no AS no, $int AS int, $big AS big, \
                 $float AS float, $whole AS whole, $text AS text, $list AS list, \
                 $empty AS empty, $map AS map, $nested AS nested";
    let got = answer(&post(
        &context,
        "/api/v1/gql",
        &json!({"query": query, "params": params.clone()}),
    ));
    let row = &got["results"][0];
    for key in [
        "yes", "no", "int", "float", "whole", "text", "list", "empty", "map", "nested",
    ] {
        assert_eq!(row[key], params[key], "{key}: {got}");
    }
    // An integer beyond 2^53 - 1 comes back exact, in the typed encoding's `g:Int64`.
    assert_eq!(
        row["big"],
        json!({"@type": "g:Int64", "@value": i64::MAX.to_string()}),
        "{got}"
    );
    assert_eq!(row["null_"], Value::Null, "{got}");
    assert_eq!(got["mutated"], false);
    assert_eq!(got["changes"], unchanged());
    assert!(got.get("profile").is_none(), "{got}");
}

#[test]
fn rows_carry_elements_paths_and_maps() {
    let context = builder().build();
    let got = answer(&post(
        &context,
        "/api/v1/gql",
        &json!({"query": "MATCH p = (a:person {name: 'marko'})-[e:knows]->(b) \
                          RETURN a, e, p, {who: b.name} AS m ORDER BY b.name"}),
    ));
    let rows = got["results"].as_array().expect("rows");
    assert_eq!(rows.len(), 2, "{got}");
    // Elements and paths in the typed encoding.
    assert_eq!(rows[0]["a"]["@type"], "g:Vertex", "{got}");
    assert_eq!(rows[0]["a"]["@value"]["label"], "person", "{got}");
    assert_eq!(rows[0]["a"]["@value"]["labels"], json!(["person"]), "{got}");
    assert_eq!(
        rows[0]["a"]["@value"]["properties"]["name"], "marko",
        "{got}"
    );
    assert_eq!(rows[0]["e"]["@type"], "g:Edge", "{got}");
    assert_eq!(rows[0]["e"]["@value"]["label"], "knows", "{got}");
    assert_eq!(rows[0]["e"]["@value"]["out_v_label"], "person", "{got}");
    assert_eq!(rows[0]["e"]["@value"]["in_v_label"], "person", "{got}");
    assert_eq!(rows[0]["p"]["@type"], "g:Path", "{got}");
    assert_eq!(
        rows[0]["p"]["@value"]["objects"].as_array().map(Vec::len),
        Some(3),
        "{got}"
    );
    assert_eq!(rows[0]["m"], json!({"who": "josh"}), "{got}");
    // A non-finite float is a typed double, never invalid JSON.
    let got = answer(&post(
        &context,
        "/api/v1/gql",
        &json!({"query": "RETURN 0.0 / 0.0 AS nan"}),
    ));
    assert_eq!(
        got["results"][0]["nan"],
        json!({"@type": "g:Double", "@value": "NaN"}),
        "{got}"
    );
}

#[test]
fn errors_are_answered_with_the_status_of_their_code() {
    let context = builder().build();
    for (body, status) in [
        (json!({"query": "MATCH (p RETURN p"}), 400),
        (json!({"query": "RETURN $x AS x", "params": {}}), 400),
        (
            json!({"query": "MATCH (p:person) RETURN p.name / 0 AS x", "options": {"profile": true}}),
            422,
        ),
    ] {
        let got = problem(&post(&context, "/api/v1/gql", &body), status);
        assert!(got["detail"].is_string(), "{got}");
        assert!(got["code"].is_u64(), "{got}");
        assert!(got.get("mutated").is_none(), "{got}");
        assert_eq!(
            got.get("profile").is_some(),
            body["options"]["profile"] == true,
            "the partial profile when asked: {got}"
        );
    }
    // Parameters that are no object are a 400 before anything runs.
    let refused = post(
        &context,
        "/api/v1/gql",
        &json!({"query": "RETURN 1", "params": [1]}),
    );
    assert_eq!(refused.status(), 400);
}

#[test]
fn a_saved_gql_query_takes_its_arguments_by_name_and_writes() {
    let context = builder().build();
    let read = answer(&post(
        &context,
        "/api/v1/query",
        &json!({"name": "older", "params": {"min": 30}}),
    ));
    let names: Vec<&Value> = read["results"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| &row["p"]["@value"]["properties"]["name"])
        .collect();
    assert_eq!(names, [&json!("josh"), &json!("peter")], "{read}");
    // The default fills an omitted parameter; a wrong type is the call's error.
    let defaulted = answer(&post(&context, "/api/v1/query", &json!({"name": "older"})));
    assert_eq!(defaulted["results"], read["results"], "{defaulted}");
    let wrong = post(
        &context,
        "/api/v1/query",
        &json!({"name": "older", "params": {"min": "thirty"}}),
    );
    let wrong = problem(&wrong, wrong.status());
    assert!(
        wrong["status"].as_u64().is_some_and(|s| s >= 400),
        "{wrong}"
    );
    // A writing query commits and says what it changed.
    let added = answer(&post(
        &context,
        "/api/v1/query",
        &json!({"name": "add", "params": {"name": "Rome"}}),
    ));
    assert!(added["commit_seq"].is_u64(), "{added}");
    assert_eq!(
        added,
        json!({"results": [{"name": "Rome"}], "mutated": true,
               "changes": {"data": true, "schema": false, "definitions": false},
               "counters": one_vertex_created(), "commit_seq": added["commit_seq"]})
    );
    // A query in Rhai still answers in the same shape.
    let names = answer(&post(&context, "/api/v1/query", &json!({"name": "names"})));
    assert_eq!(
        names,
        json!({"results": ["josh", "marko", "peter", "vadas"], "mutated": false,
               "changes": unchanged(), "counters": zero_counters(), "commit_seq": null})
    );
}

#[test]
fn the_allow_list_mode_keeps_its_rules_for_a_saved_gql_query() {
    let policy = AccessPolicy::read_only()
        .allow(ActionKind::Create, ResourceKind::Data)
        .allow(ActionKind::Update, ResourceKind::Data);
    let selection = SavedQuerySelection::of(["gql"], Vec::<String>::new());
    let context = builder().api_allow_list(selection.clone(), policy).build();
    let read = answer(&post(
        &context,
        "/api/v1/query",
        &json!({"name": "older", "params": {"min": 30}}),
    ));
    assert!(read["results"].is_array(), "{read}");
    let added = answer(&post(
        &context,
        "/api/v1/query",
        &json!({"name": "add", "params": {"name": "Oslo"}}),
    ));
    assert_eq!(added["mutated"], true, "{added}");
    // Not selected: 403, whatever its language.
    let refused = post(&context, "/api/v1/query", &json!({"name": "names"}));
    assert_eq!(refused.status(), 403);
    // `POST /api/v1/gql` is not offered in the allow-list mode.
    let refused = post(&context, "/api/v1/gql", &json!({"query": "RETURN 1 AS x"}));
    assert_eq!(refused.status(), 403);
    // A policy without creating data denies the writing query: 403.
    let reading = builder()
        .api_allow_list(selection, AccessPolicy::read_only())
        .build();
    let denied = problem(
        &post(
            &reading,
            "/api/v1/query",
            &json!({"name": "add", "params": {"name": "Oslo"}}),
        ),
        403,
    );
    assert_eq!(denied["code"], 2004, "{denied}");
    assert!(denied.get("mutated").is_none(), "{denied}");
    // A request the host marked read-only reads, its writes denied.
    let body = json!({"name": "add", "params": {"name": "Bern"}}).to_string();
    let mut marked = Request::new(Method::Post, "/api/v1/query", Cursor::new(body.as_bytes()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()));
    marked.mark_read_only();
    let full = builder().build();
    let denied = problem(&handle(&full, marked), 403);
    assert_eq!(denied["code"], 2004, "{denied}");
}

/// A raw JSON text posted to `url`.
fn post_text(context: &Arc<Context>, url: &str, body: &str) -> Response {
    let request = Request::new(Method::Post, url, Cursor::new(body.as_bytes().to_vec()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()));
    handle(context, request)
}

#[test]
fn an_integer_literal_beyond_int64_is_a_400_on_every_query_endpoint() {
    let context = builder().build();
    for (url, body) in [
        (
            "/api/v1/gql",
            r#"{"query": "RETURN $x AS x", "params": {"x": 100000000000000000000}}"#,
        ),
        (
            "/api/v1/gremlin",
            r#"{"query": "x", "params": {"x": 9223372036854775808}}"#,
        ),
        (
            "/api/v1/query",
            r#"{"name": "older", "params": {"min": -9223372036854775809}}"#,
        ),
    ] {
        let response = post_text(&context, url, body);
        let text = String::from_utf8_lossy(response.body()).into_owned();
        assert_eq!(response.status(), 400, "{url}: {text}");
        assert!(text.contains("outside the int64 range"), "{url}: {text}");
    }
    // The same number as a float, or as a tagged int64 within range, is accepted.
    let got = answer(&post_text(
        &context,
        "/api/v1/gql",
        r#"{"query": "RETURN $x AS x, $y AS y", "params": {"x": 1e20,
            "y": {"@type": "g:Int64", "@value": "-9223372036854775808"}}}"#,
    ));
    assert_eq!(got["results"][0]["x"], json!(1e20), "{got}");
    assert_eq!(
        got["results"][0]["y"],
        json!({"@type": "g:Int64", "@value": "-9223372036854775808"}),
        "{got}"
    );
}

#[test]
fn typed_parameters_come_back_in_the_same_encoding() {
    let context = builder().build();
    let params = json!({
        "id": {"@type": "g:UUID", "@value": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"},
        "day": {"@type": "gx:LocalDate", "@value": "2024-03-02"},
        "obj": {"@type": "graphersal:Object", "@value": {"@type": "mine"}},
    });
    let got = answer(&post(
        &context,
        "/api/v1/gql",
        &json!({"query": "RETURN $id AS id, $day AS day, $obj AS obj", "params": params}),
    ));
    for key in ["id", "day", "obj"] {
        assert_eq!(got["results"][0][key], params[key], "{key}: {got}");
    }
    // A vertex is no parameter.
    let refused = post(
        &context,
        "/api/v1/gremlin",
        &json!({"query": "x", "params": {"x": {"@type": "g:Vertex", "@value": {}}}}),
    );
    let text = String::from_utf8_lossy(refused.body()).into_owned();
    assert!(text.contains("not a data value"), "{text}");
}
