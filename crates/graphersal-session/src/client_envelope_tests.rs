//! The one envelope of the client path (`POST /api/v1/gql|gremlin|query`, `crate::envelope`):
//! a success is `200` `{results, columns?, mutated, changes, counters, commit_seq, profile?}`
//! (no `ok`; `columns` only for GQL), a failure the status of its code with its problem
//! document (the partial `profile` as an extension when asked); `options.limit` and
//! `options.timeout_ms`.

use super::*;
use crate::{ApiAnswer, QueryOptions, Session, SessionPresets};
use graphersal::auth::{AccessPolicy, ActionKind, ResourceKind};
use graphersal::exec::CancelToken;
use std::sync::Arc;

fn modern_with(presets: SessionPresets) -> Session {
    let mut s = Session::with_presets(presets);
    s.load_sample("modern").expect("the modern sample");
    for spec in [
        json!({"name": "older", "language": "gql",
               "params": [{"name": "min", "schema": {"type": "integer"}, "default": 30}],
               "body": "MATCH (p:person) WHERE p.age > $min RETURN p.name AS name ORDER BY name"}),
        json!({"name": "add", "language": "gql",
               "params": [{"name": "name", "schema": {"type": "string"}}],
               "body": "INSERT (c:city {name: $name}) RETURN c.name AS name"}),
        json!({"name": "names", "params": [],
               "body": "fn names() { g.v().has_label(\"person\").values(\"name\").order() }"}),
    ] {
        let answer = s.define_query(&spec);
        assert_eq!(answer["ok"], true, "{spec}: {answer}");
    }
    s
}

fn modern() -> Session {
    modern_with(SessionPresets::new())
}

fn playground() -> Arc<dyn graphersal::auth::Authorizer> {
    crate::playground_authorizer()
}

fn gql(s: &mut Session, query: &str, options: &QueryOptions) -> ApiAnswer {
    s.run_gql_text(
        query,
        &Value::Null,
        options,
        playground(),
        &CancelToken::new(),
    )
}

fn gremlin(s: &mut Session, query: &str, options: &QueryOptions) -> ApiAnswer {
    s.run_gremlin_text(
        query,
        &Value::Null,
        options,
        playground(),
        &CancelToken::new(),
    )
}

fn saved(s: &mut Session, name: &str, params: Value, options: &QueryOptions) -> ApiAnswer {
    s.run_saved_query_text(name, &params, options, playground(), &CancelToken::new())
}

/// The keys of a JSON object, sorted.
fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    keys
}

/// `wanted` sorted, to compare with [`keys`].
fn sorted<'a>(mut wanted: Vec<&'a str>) -> Vec<&'a str> {
    wanted.sort_unstable();
    wanted
}

/// The problem of a failed answer, checked for its status and the body's agreement with it.
fn problem(answer: &ApiAnswer, status: u16, code: u64) -> Value {
    assert_eq!(answer.status(), status, "{answer:?}");
    assert!(!answer.is_ok());
    assert_eq!(answer.content_type(), crate::problem::PROBLEM_CONTENT_TYPE);
    let body = answer.to_value();
    assert_eq!(body["status"], status, "{body}");
    assert_eq!(body["code"], code, "{body}");
    for key in ["ok", "results", "counters"] {
        assert!(body.get(key).is_none(), "{key}: {body}");
    }
    body
}

/// The number of `city` vertices.
fn cities(s: &mut Session) -> Value {
    gql(
        s,
        "MATCH (c:city) RETURN count(c) AS n",
        &QueryOptions::default(),
    )
    .to_value()["results"][0]["n"]
        .clone()
}

#[test]
fn a_success_has_the_envelopes_keys_and_columns_only_for_gql() {
    let mut s = modern();
    let plain = QueryOptions::default();
    let read = gql(
        &mut s,
        "MATCH (p:person) RETURN p.name AS who, p.age",
        &plain,
    );
    assert_eq!(read.status(), 200);
    assert_eq!(read.content_type(), "application/json");
    let body = read.to_value();
    assert_eq!(
        keys(&body),
        sorted(vec![
            "results",
            "columns",
            "mutated",
            "changes",
            "counters",
            "commit_seq"
        ]),
        "{body}"
    );
    assert_eq!(body["columns"], json!(["who", "p.age"]));
    // An empty result keeps its columns; a write without RETURN has none.
    let empty = gql(&mut s, "MATCH (p:nobody) RETURN p.name AS name", &plain).to_value();
    assert_eq!(empty["columns"], json!(["name"]), "{empty}");
    assert_eq!(empty["results"], json!([]), "{empty}");
    let write = gql(&mut s, "INSERT (:city {name: 'Rome'})", &plain).to_value();
    assert_eq!(write["columns"], json!([]), "{write}");
    // A GQL saved query has its columns, a Gremlin text and a Rhai saved query none.
    let older = saved(&mut s, "older", Value::Null, &plain).to_value();
    assert_eq!(older["columns"], json!(["name"]), "{older}");
    let inserted = gql(
        &mut s,
        "INSERT (c:city {name: 'Oslo'}) RETURN c.name AS name",
        &plain,
    );
    assert_eq!(
        inserted.to_value()["columns"],
        json!(["name"]),
        "{inserted:?}"
    );
    // Not yet: a GQL saved query that writes runs in the call's own unit and comes back as its
    // values (`run_returned_writes`), without its columns.
    let added = saved(&mut s, "add", json!({"name": "Bern"}), &plain).to_value();
    assert_eq!(added["results"], json!([{"name": "Bern"}]), "{added}");
    let names = saved(&mut s, "names", Value::Null, &plain).to_value();
    assert_eq!(
        keys(&names),
        sorted(vec![
            "results",
            "mutated",
            "changes",
            "counters",
            "commit_seq"
        ]),
        "{names}"
    );
    let text = gremlin(&mut s, "g.v().count()", &plain).to_value();
    assert_eq!(
        keys(&text),
        sorted(vec![
            "results",
            "mutated",
            "changes",
            "counters",
            "commit_seq"
        ]),
        "{text}"
    );
    // The members in the documented order, `run_id` and `profile` last.
    let text = gql(
        &mut s,
        "MATCH (p:person) RETURN p.age AS years",
        &QueryOptions::new().with_profile(true),
    )
    .with_run_id(Some(9))
    .into_body();
    let at = |key: &str| {
        text.find(&format!("\"{key}\":"))
            .unwrap_or_else(|| panic!("{key} in {text}"))
    };
    let order = [
        "results",
        "columns",
        "mutated",
        "changes",
        "counters",
        "commit_seq",
        "run_id",
        "profile",
    ];
    assert!(text.starts_with("{\"results\":"), "{text}");
    assert!(
        order.windows(2).all(|pair| at(pair[0]) < at(pair[1])),
        "{text}"
    );
    let profiled: Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(profiled["run_id"], 9, "{profiled}");
    assert!(profiled["profile"]["metrics"].is_array(), "{profiled}");
}

#[test]
fn every_class_of_failure_has_its_status() {
    let mut s = modern();
    let plain = QueryOptions::default();
    // Validation: 400.
    problem(&gql(&mut s, "MATCH (p RETURN p", &plain), 400, 1001);
    problem(&saved(&mut s, "nope", Value::Null, &plain), 404, 1010);
    problem(&saved(&mut s, "add", Value::Null, &plain), 400, 1005);
    let script = problem(&gremlin(&mut s, "g.v(.", &plain), 400, 1001);
    assert_eq!(
        script["details"]["position"],
        json!({"line": 1, "column": 5}),
        "{script}"
    );
    // Permission: 403.
    let denied = s.run_gql_text(
        "INSERT (:city {name: 'x'})",
        &Value::Null,
        &plain,
        crate::read_only_authorizer(),
        &CancelToken::new(),
    );
    problem(&denied, 403, 2004);
    let no_execute = s.run_saved_query_text(
        "older",
        &Value::Null,
        &plain,
        crate::authorizer_for(
            false,
            Some(&AccessPolicy::allow_all().deny(ActionKind::Execute, ResourceKind::Definition)),
        ),
        &CancelToken::new(),
    );
    assert_eq!(no_execute.status(), 403, "{no_execute:?}");
    // Execution: 422, the write rolled back.
    let failed = problem(
        &gql(
            &mut s,
            "INSERT (c:city {name: 'Oslo'}) WITH c RETURN 1 / 0 AS x",
            &plain,
        ),
        422,
        3007,
    );
    assert_eq!(failed["title"], "Arithmetic error", "{failed}");
    assert!(failed.get("mutated").is_none(), "{failed}");
    assert_eq!(cities(&mut s), 0);
    // Cancelled: 409.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let stopped = s.run_gremlin_text(
        "g.v().count()",
        &Value::Null,
        &plain,
        playground(),
        &cancelled,
    );
    problem(&stopped, 409, 6001);
    // The instance names the run.
    let named = gql(&mut s, "MATCH (p RETURN p", &plain).with_instance("/api/v1/runs/c/1");
    assert_eq!(named.to_value()["instance"], "/api/v1/runs/c/1");
}

#[test]
fn a_failure_carries_the_partial_profile_when_asked() {
    let mut s = modern();
    let profiled = QueryOptions::new().with_profile(true);
    let failed = problem(
        &gql(&mut s, "MATCH (p:person) RETURN p.name / 0 AS x", &profiled),
        422,
        3007,
    );
    assert!(failed["profile"]["metrics"].is_array(), "{failed}");
    // A failure before anything ran: the (empty) profile all the same.
    let syntax = problem(&gql(&mut s, "MATCH (p RETURN p", &profiled), 400, 1001);
    assert!(syntax.get("profile").is_some(), "{syntax}");
    // Without the option: no member.
    let plain = problem(
        &gql(
            &mut s,
            "MATCH (p:person) RETURN p.name / 0 AS x",
            &QueryOptions::default(),
        ),
        422,
        3007,
    );
    assert!(plain.get("profile").is_none(), "{plain}");
}

#[test]
fn the_limit_refuses_more_results_and_rolls_a_write_back() {
    let mut s = modern();
    let limit = |n: u64| QueryOptions::new().with_limit(Some(n));
    // Within the limit: the results.
    let within = gql(&mut s, "MATCH (p:person) RETURN p.name AS name", &limit(4));
    assert_eq!(within.status(), 200, "{within:?}");
    assert_eq!(
        within.to_value()["results"].as_array().map(Vec::len),
        Some(4)
    );
    // Above it: 6005, its numbers in `details`.
    let above = problem(
        &gql(&mut s, "MATCH (p:person) RETURN p.name AS name", &limit(3)),
        422,
        6005,
    );
    assert_eq!(above["details"], json!({"limit": 3, "count": 4}), "{above}");
    // A Gremlin traversal, a computed list and a saved query alike.
    problem(&gremlin(&mut s, "g.v()", &limit(5)), 422, 6005);
    problem(&gremlin(&mut s, "[1, 2, 3]", &limit(2)), 422, 6005);
    assert_eq!(gremlin(&mut s, "[1, 2, 3]", &limit(3)).status(), 200);
    assert_eq!(gremlin(&mut s, "42", &limit(1)).status(), 200);
    problem(&gremlin(&mut s, "42", &limit(0)), 422, 6005);
    problem(&saved(&mut s, "names", Value::Null, &limit(1)), 422, 6005);
    // A write answering more rows than allowed is rolled back.
    let write = problem(
        &gql(
            &mut s,
            "UNWIND [1, 2, 3] AS i INSERT (c:city {n: i}) RETURN c.n AS n",
            &limit(2),
        ),
        422,
        6005,
    );
    assert!(write.get("mutated").is_none(), "{write}");
    assert_eq!(cities(&mut s), 0);
    let kept = gql(
        &mut s,
        "UNWIND [1, 2, 3] AS i INSERT (c:city {n: i}) RETURN c.n AS n",
        &limit(3),
    );
    assert_eq!(kept.to_value()["mutated"], true, "{kept:?}");
    assert_eq!(cities(&mut s), 3);
}

#[test]
fn the_timeout_stops_a_run_and_never_raises_a_preset() {
    // Lower bounds only (the rule on machine-dependent tests): a run stopped by its timeout ran
    // at least that long.
    let mut s = modern();
    let short = QueryOptions::new().with_timeout_ms(Some(100));
    // The script budget between traversals.
    let started = std::time::Instant::now();
    let looped = problem(
        &gremlin(&mut s, "let n = 0; loop { n += 1; }", &short),
        422,
        6002,
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    assert!(
        looped["detail"]
            .as_str()
            .is_some_and(|d| d.contains("100 ms")),
        "{looped}"
    );
    // A traversal's evaluation timeout.
    let started = std::time::Instant::now();
    problem(
        &gremlin(
            &mut s,
            "g.inject(1).repeat(__.identity()).times(1000000000).count()",
            &short,
        ),
        422,
        6002,
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(100));
    // The next run without the option has no budget of its own.
    assert_eq!(
        gremlin(
            &mut s,
            "let n = 0; for i in 0..1000 { n += i; } n",
            &QueryOptions::default()
        )
        .status(),
        200
    );
    // A request never raises the presets: the smaller of both stops the run.
    let mut capped = modern_with(SessionPresets::new().with_script_timeout_ms(Some(100)));
    let long = QueryOptions::new().with_timeout_ms(Some(600_000));
    let stopped = problem(
        &gremlin(&mut capped, "let n = 0; loop { n += 1; }", &long),
        422,
        6002,
    );
    assert!(
        stopped["detail"]
            .as_str()
            .is_some_and(|d| d.contains("100 ms")),
        "{stopped}"
    );
}
