//! Tests of a saved query written in Rhai called by name through `POST /api/v1/query` (perf wave
//! 3 S1b: graphersal-session's client path calls it with the arguments as values, no call text
//! parsed), at the boundary without an HTTP library: bodies that return a traversal, a list, a
//! map, a scalar, elements and paths, or nothing; typed arguments of every JSON type and of
//! every date and time format; defaults and refused arguments; the authorizer's `Execute`
//! denial and the read-only refusal of a writing query; the change feed after a write; and the
//! allow-list mode's rules.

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

/// The saved queries of the tests, all written in Rhai; `api/*` is the allow-list's folder.
const QUERIES: &str = r#"
g.define_query(#{name: "names", folder: "api",
    body: "fn names() { g.v().has_label(\"person\").values(\"name\").order() }"});
g.define_query(#{name: "people", folder: "api",
    body: "fn people() { g.v().has_label(\"person\").order().by(\"name\") }"});
g.define_query(#{name: "paths", body: "fn paths() { g.v(1).out(\"knows\").path() }"});
g.define_query(#{name: "listed",
    body: "fn listed() { g.v().has_label(\"software\").values(\"name\").order().to_list() }"});
g.define_query(#{name: "summary",
    body: "fn summary() { #{people: g.v().has_label(\"person\").count().next(), tags: [\"a\", ()]} }"});
g.define_query(#{name: "answer", body: "fn answer() { 42 }"});
g.define_query(#{name: "nothing", body: "fn nothing() { () }"});
g.define_query(#{name: "elements",
    body: "fn elements() { [g.v(1).next(), g.v(1).out_e(\"knows\").order().by(T.id).next()] }"});
g.define_query(#{name: "echo", folder: "api", params: #{x: #{schema: #{}}},
    body: "fn echo(x) { [x, type_of(x)] }"});
g.define_query(#{name: "on_day", params: #{day: #{schema: #{type: "string", format: "date"}}},
    body: "fn on_day(day) { [day, type_of(day), day + duration(\"P1D\")] }"});
g.define_query(#{name: "at", params: #{t: #{schema: #{type: "string", format: "date-time"}}},
    body: "fn at(t) { [t, type_of(t)] }"});
g.define_query(#{name: "older", folder: "api",
    params: #{age: #{schema: #{type: "integer", maximum: 150}, default: 30}},
    body: "fn older(age) { g.v().has(\"age\", P.gt(age)).values(\"name\").order() }"});
g.define_query(#{name: "add", folder: "api", params: #{name: "string"},
    body: "fn add(name) { g.add_v(\"city\").property(\"name\", name).values(\"name\") }"});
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

fn request(method: Method, url: &str, body: &str) -> Request<'static> {
    Request::new(method, url, Cursor::new(body.as_bytes().to_vec()))
        .with_header("Host", HOST)
        .with_header("Content-Type", "application/json")
        .with_body_length(Some(body.len()))
}

fn call(context: &Arc<Context>, body: &Value) -> Response {
    handle(
        context,
        request(Method::Post, "/api/v1/query", &body.to_string()),
    )
}

/// The JSON answer of status 200.
fn answer(response: &Response) -> Value {
    let text = String::from_utf8_lossy(response.body()).into_owned();
    assert_eq!(response.status(), 200, "{text}");
    serde_json::from_str(&text).expect("a JSON answer")
}

/// The problem document of a failed call (status 400 or above, the code's).
fn failure(response: &Response) -> Value {
    let text = String::from_utf8_lossy(response.body()).into_owned();
    assert!(response.status() >= 400, "{text}");
    let problem: Value = serde_json::from_str(&text).expect("a JSON answer");
    assert_eq!(problem["status"], response.status(), "{problem}");
    assert!(problem["code"].is_u64(), "{problem}");
    assert!(problem.get("mutated").is_none(), "nothing kept: {problem}");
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

/// The answer of a read that succeeded with `results`.
fn read(results: Value) -> Value {
    json!({"results": results, "mutated": false, "changes": unchanged(),
           "counters": zero_counters(), "commit_seq": null})
}

#[test]
fn every_kind_of_returned_value_is_answered_as_results() {
    let context = builder().build();
    let ask = |name: &str| answer(&call(&context, &json!({"name": name})));
    assert_eq!(
        ask("names"),
        read(json!(["josh", "marko", "peter", "vadas"]))
    );
    assert_eq!(ask("listed"), read(json!(["lop", "ripple"])));
    assert_eq!(
        ask("summary"),
        read(json!([{"people": 4, "tags": ["a", null]}]))
    );
    assert_eq!(ask("answer"), read(json!([42])));
    assert_eq!(ask("nothing"), read(json!([])));
    let people = ask("people");
    let people = people["results"].as_array().expect("rows");
    assert_eq!(people.len(), 4);
    // Elements and paths in the typed encoding.
    assert_eq!(people[0]["@type"], "g:Vertex");
    assert_eq!(people[0]["@value"]["label"], "person");
    assert_eq!(people[0]["@value"]["properties"]["name"], "josh");
    let paths = ask("paths");
    let paths = paths["results"].as_array().expect("paths");
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert_eq!(paths[0]["@type"], "g:Path", "{paths:?}");
    assert_eq!(paths[0]["@value"]["labels"], json!([[], []]), "{paths:?}");
    let objects = &paths[0]["@value"]["objects"];
    assert_eq!(objects.as_array().map(Vec::len), Some(2), "{paths:?}");
    assert_eq!(
        objects[0]["@value"]["properties"]["name"], "marko",
        "{paths:?}"
    );
    let elements = ask("elements");
    assert_eq!(elements["results"][0]["@type"], "g:Vertex", "{elements}");
    assert_eq!(elements["results"][0]["@value"]["id"], "1", "{elements}");
    assert_eq!(elements["results"][1]["@type"], "g:Edge", "{elements}");
    assert_eq!(
        elements["results"][1]["@value"]["label"], "knows",
        "{elements}"
    );
    assert_eq!(elements["results"][1]["@value"]["out_v"], "1", "{elements}");
}

#[test]
fn typed_arguments_of_every_json_type_and_dates_reach_the_body() {
    let context = builder().build();
    let echo = |x: Value| {
        answer(&call(
            &context,
            &json!({"name": "echo", "params": {"x": x}}),
        ))
    };
    for (value, ty) in [
        (json!(null), "()"),
        (json!(true), "bool"),
        (json!(-42), "i64"),
        (json!(2.5), "f64"),
        (json!(2.0), "f64"),
        (json!("2024-03-02"), "string"),
        (json!("quote \" and \\ and\nline"), "string"),
        (json!([1, "a", null, [2.5]]), "array"),
        (json!({"y": 1, "x": {"z": []}}), "map"),
    ] {
        assert_eq!(echo(value.clone()), read(json!([value, ty])), "{value}");
    }
    // An integer beyond 2^53 - 1 comes back exact, in the typed encoding's `g:Int64`.
    assert_eq!(
        echo(json!(i64::MAX)),
        read(json!([{"@type": "g:Int64", "@value": i64::MAX.to_string()}, "i64"]))
    );
    // A date parameter takes the ISO text and the body gets a date.
    let day = answer(&call(
        &context,
        &json!({"name": "on_day", "params": {"day": "2024-02-28"}}),
    ));
    assert_eq!(
        day,
        read(json!([
            {"@type": "gx:LocalDate", "@value": "2024-02-28"},
            "date",
            {"@type": "gx:LocalDate", "@value": "2024-02-29"}
        ]))
    );
    let at = answer(&call(
        &context,
        &json!({"name": "at", "params": {"t": "2024-05-01T09:30:00+02:00"}}),
    ));
    assert_eq!(
        at,
        read(json!([
            {"@type": "gx:OffsetDateTime", "@value": "2024-05-01T09:30:00+02:00"},
            "datetime"
        ]))
    );
    // Not a date: the call's problem.
    for bad in [
        json!("yesterday"),
        json!(20240228),
        json!("2024-05-01T09:30:00+02:00"),
    ] {
        let refused = failure(&call(
            &context,
            &json!({"name": "on_day", "params": {"day": bad}}),
        ));
        assert!(
            refused["detail"]
                .as_str()
                .is_some_and(|m| m.contains("day")),
            "{refused}"
        );
    }
}

#[test]
fn defaults_and_refused_arguments() {
    let context = builder().build();
    let ask_call = |params: Value| call(&context, &json!({"name": "older", "params": params}));
    let ask = |params: Value| answer(&ask_call(params));
    let defaulted = answer(&call(&context, &json!({"name": "older"})));
    assert_eq!(defaulted, read(json!(["josh", "peter"])));
    assert_eq!(ask(json!(null)), defaulted);
    assert_eq!(
        ask(json!({"age": 28})),
        read(json!(["josh", "marko", "peter"]))
    );
    for params in [
        json!({"age": "28"}),
        json!({"age": 28.5}),
        json!({"age": 200}),
        json!({"years": 28}),
    ] {
        let refused = failure(&ask_call(params.clone()));
        assert!(refused["detail"].is_string(), "{params}: {refused}");
    }
    let missing = failure(&call(&context, &json!({"name": "add"})));
    assert_eq!(missing["status"], 400, "{missing}");
    let unknown = failure(&call(&context, &json!({"name": "nope"})));
    assert_eq!(unknown["code"], 1010, "{unknown}");
    assert_eq!(unknown["status"], 404, "{unknown}");
    // Parameters that are no object are a 400 before anything runs.
    assert_eq!(
        call(&context, &json!({"name": "older", "params": [28]})).status(),
        400
    );
}

#[test]
fn a_writing_query_commits_feeds_the_changes_and_is_refused_when_read_only() {
    let context = builder().build();
    let version = |context: &Arc<Context>| {
        let response = handle(context, request(Method::Get, "/api/v1/changes", ""));
        answer(&response)["version"].as_u64().expect("a version")
    };
    let before = version(&context);
    let added = answer(&call(
        &context,
        &json!({"name": "add", "params": {"name": "Rome"}}),
    ));
    assert!(added["commit_seq"].is_u64(), "{added}");
    assert_eq!(
        added,
        json!({"results": ["Rome"], "mutated": true,
               "changes": {"data": true, "schema": false, "definitions": false},
               "counters": one_vertex_created(), "commit_seq": added["commit_seq"]})
    );
    assert!(version(&context) > before);
    // A request the host marked read-only: the write is denied (403), nothing changes.
    let body = json!({"name": "add", "params": {"name": "Bern"}}).to_string();
    let mut marked = request(Method::Post, "/api/v1/query", &body);
    marked.mark_read_only();
    let denied = failure(&handle(&context, marked));
    assert_eq!(denied["status"], 403, "{denied}");
    let cities = handle(
        &context,
        request(
            Method::Post,
            "/api/v1/gql",
            &json!({"query": "MATCH (c:city) RETURN c.name AS name"}).to_string(),
        ),
    );
    assert_eq!(answer(&cities)["results"], json!([{"name": "Rome"}]));
}

#[test]
fn the_allow_list_mode_keeps_its_rules_for_rhai_queries() {
    let selection = SavedQuerySelection::of(["api"], Vec::<String>::new());
    let policy = AccessPolicy::read_only()
        .allow(ActionKind::Create, ResourceKind::Data)
        .allow(ActionKind::Update, ResourceKind::Data);
    let context = builder().api_allow_list(selection.clone(), policy).build();
    let names = answer(&call(&context, &json!({"name": "names"})));
    assert_eq!(names, read(json!(["josh", "marko", "peter", "vadas"])));
    let older = answer(&call(
        &context,
        &json!({"name": "older", "params": {"age": 31}}),
    ));
    assert_eq!(older, read(json!(["josh", "peter"])));
    let added = answer(&call(
        &context,
        &json!({"name": "add", "params": {"name": "Oslo"}}),
    ));
    assert_eq!(added["mutated"], true, "{added}");
    // Not selected, or no such query: 403 alike.
    for name in ["answer", "nope"] {
        assert_eq!(
            call(&context, &json!({"name": name})).status(),
            403,
            "{name}"
        );
    }
    // A policy that denies the write: 403.
    let reading = builder()
        .api_allow_list(selection.clone(), AccessPolicy::read_only())
        .build();
    let denied = failure(&call(
        &reading,
        &json!({"name": "add", "params": {"name": "Oslo"}}),
    ));
    assert_eq!(denied["status"], 403, "{denied}");
    // A policy without `Execute` on saved queries: the call is refused before it runs.
    let no_execute = builder()
        .api_allow_list(
            selection,
            AccessPolicy::allow_all().deny(ActionKind::Execute, ResourceKind::Definition),
        )
        .build();
    let refused = failure(&call(&no_execute, &json!({"name": "names"})));
    assert_eq!(refused["status"], 403, "{refused}");
    assert!(
        refused["detail"]
            .as_str()
            .is_some_and(|m| m.contains("Execute")),
        "{refused}"
    );
}
