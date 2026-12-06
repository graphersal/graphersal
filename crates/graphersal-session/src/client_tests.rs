//! Differential tests of the client path (`client.rs`): every answer of `Session::run_gql` and of
//! `Session::run_saved_query` for a query written in GQL equals, value for value, the answer of
//! the same call written as Rhai call text and run through the engine (`run_for_api`, the path
//! these calls took before), and leaves the same graph behind. JSON values are compared, not
//! bytes (the field order may differ). Two differences are normalized: an error raised while
//! Rhai evaluated the call text carries the `position` of that text, which a client never wrote
//! (the client path has none), and a profile's timings differ between any two runs.

use super::*;
use crate::{RunOptions, Session, SessionPresets};
use graphersal::auth::{AccessPolicy, Authorizer};
use graphersal::exec::CancelToken;
use graphersal::script::ScriptLimits;
use std::sync::Arc;

fn session_with(presets: SessionPresets) -> Session {
    let mut s = Session::with_presets(presets);
    s.load_sample("modern").expect("the modern sample");
    s
}

fn modern() -> Session {
    session_with(SessionPresets::new())
}

/// The answer of the GQL call through its Rhai call text (the former path).
fn gql_via_call_text(
    s: &mut Session,
    query: &str,
    params: &Value,
    options: &RunOptions,
    authorizer: Arc<dyn Authorizer>,
    cancel: &CancelToken,
) -> Value {
    let script = match gql_call_text(query, params) {
        Ok(script) => script,
        Err(err) => return api_failure(err.to_string(), err.code()),
    };
    s.run_for_api(&script, options, authorizer, cancel, || {
        "the GQL query failed".to_string()
    })
}

/// The answer of the saved-query call through its Rhai call text (the former path).
fn query_via_call_text(
    s: &mut Session,
    name: &str,
    params: &Value,
    authorizer: Arc<dyn Authorizer>,
    cancel: &CancelToken,
) -> Value {
    let script = match query_call_text(name, params) {
        Ok(script) => script,
        Err(err) => return api_failure(err.to_string(), err.code()),
    };
    s.run_for_api(&script, &RunOptions::default(), authorizer, cancel, || {
        format!("the saved query \"{name}\" failed")
    })
}

/// `value` without what may differ between the paths and runs: the call text's `position` of
/// an error, the timings and memory figures of a profile.
/// The answer's `counters` and `commit_seq` are checked and taken out (`without_commit_fields`).
fn normalized(value: Value) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in [
                    "duration_ns",
                    "percent_duration",
                    "timing",
                    "query_memory",
                    "memory",
                ] {
                    map.remove(key);
                }
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut value = super::without_commit_fields(value);
    if let Some(error) = value.get_mut("error").and_then(Value::as_object_mut) {
        error.remove("position");
    }
    if let Some(profile) = value.get_mut("profile") {
        strip(profile);
    }
    value
}

/// The whole graph as data (its GraphSON save, independent of the session's presets).
fn graph_state(s: &mut Session) -> Value {
    s.save_graphson().expect("the graph is saved")
}

/// Runs one GQL call on two fresh sessions built by `setup`, through the call text and through
/// the client path, and asserts equal answers and equal graphs after; answers the client path's.
fn same_gql(
    setup: &dyn Fn() -> Session,
    query: &str,
    params: Value,
    options: &RunOptions,
    authorizer: &dyn Fn() -> Arc<dyn Authorizer>,
) -> Value {
    let cancel = CancelToken::new();
    let mut before = setup();
    let mut after = setup();
    let old = gql_via_call_text(&mut before, query, &params, options, authorizer(), &cancel);
    let new = untyped_answer(after.run_gql(query, &params, options, authorizer(), &cancel));
    assert_eq!(
        normalized(old.clone()),
        normalized(new.clone()),
        "query {query} params {params}\ncall text: {old}\nclient path: {new}"
    );
    assert_eq!(graph_state(&mut before), graph_state(&mut after), "{query}");
    new
}

fn playground() -> Arc<dyn Authorizer> {
    crate::playground_authorizer()
}

#[test]
fn every_json_parameter_type_is_typed_as_the_call_text_types_it() {
    let deep = (0..10).fold(json!(1), |inner, i| json!({ format!("k{i}"): [inner] }));
    let cases = [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-7),
        json!(i64::MAX),
        json!(i64::MIN + 1),
        json!(2.5),
        json!(-0.0),
        json!(2.0),
        json!(1e300),
        json!(1.5e-9),
        json!(""),
        json!("text"),
        json!("quote \" back\\slash\nnew line\ttab \u{1} \u{7f} end"),
        json!("Grüße, 日本, 🙂"),
        json!("2024-03-02"),
        json!("4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"),
        json!([]),
        json!([1, "a", null, [2.5, false], {"x": 1}]),
        json!({}),
        json!({"b": 1, "a": [true, {"z": null}], "with space": "v", "1x": 2}),
        deep,
    ];
    for value in cases {
        let answer = same_gql(
            &modern,
            "RETURN $x AS x",
            json!({ "x": value.clone() }),
            &RunOptions::default(),
            &playground,
        );
        assert_eq!(answer["ok"], true, "{value}: {answer}");
    }
    // An integer beyond the int64 range is refused (typed encoding: never turned into a float;
    // the call text made it a float).
    let refused = modern().run_gql(
        "RETURN $x AS x",
        &json!({ "x": u64::MAX }),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("outside the int64 range")),
        "{refused}"
    );
    // Several parameters, unused ones, none.
    same_gql(
        &modern,
        "RETURN $b AS b, $a AS a",
        json!({"a": 1, "b": "two", "unused": [3]}),
        &RunOptions::default(),
        &playground,
    );
    for params in [json!(null), json!({})] {
        same_gql(
            &modern,
            "RETURN 1 AS one",
            params,
            &RunOptions::default(),
            &playground,
        );
    }
}

#[test]
fn rows_of_elements_paths_maps_and_odd_floats_are_the_call_texts() {
    for query in [
        "MATCH (p:person) RETURN p ORDER BY p.name",
        "MATCH (a:person)-[e:knows]->(b) RETURN a, e, b ORDER BY b.name",
        "MATCH p = (a:person)-[:knows]->(b) RETURN p ORDER BY b.name",
        "MATCH (p:person) RETURN {name: p.name, tags: [p.age, 1.5, null]} AS m ORDER BY p.name",
        "MATCH (p:person) RETURN p.name AS name, p.age AS age ORDER BY age DESC",
        "RETURN 0.0 / 0.0 AS nan, 1.0 / 0.0 AS inf, -1.0 / 0.0 AS ninf, [1.0 / 0.0] AS l",
        "MATCH (p:nobody) RETURN p",
        "MATCH (p:person) RETURN count(p) AS n",
    ] {
        let answer = same_gql(
            &modern,
            query,
            json!(null),
            &RunOptions::default(),
            &playground,
        );
        assert_eq!(answer["ok"], true, "{query}: {answer}");
    }
    // Ten thousand rows, unchanged by any display limit.
    let big = || {
        let mut s = modern();
        let answer = s.run_gql(
            "UNWIND range(1, 10000) AS i INSERT (:item {i: i, name: 'n' + toString(i)})",
            &json!(null),
            &RunOptions::default(),
            crate::playground_authorizer(),
            &CancelToken::new(),
        );
        assert_eq!(answer["ok"], true, "{answer}");
        s
    };
    let answer = same_gql(
        &big,
        "MATCH (n:item) RETURN n.i AS i, n.name AS name",
        json!(null),
        &RunOptions {
            max_rows: Some(1),
            ..RunOptions::default()
        },
        &playground,
    );
    assert_eq!(answer["results"].as_array().map(Vec::len), Some(10_000));
}

#[test]
fn errors_are_the_call_texts() {
    let options = RunOptions::default();
    for (query, params) in [
        ("MATCH (p RETURN p", json!(null)),
        ("RETURN $x AS x", json!({})),
        ("RETURN $x AS x", json!([1])),
        ("RETURN $x AS x", json!("text")),
        ("RETURN $x AS x", json!(5)),
        ("RETURN $x AS x", json!(true)),
        ("MATCH (p:person) RETURN p.name / 0 AS x", json!(null)),
        (
            "INSERT (p:person {name: 'cy'}) WITH p RETURN 1 / 0 AS x",
            json!(null),
        ),
        ("MATCH (p) RETURN unknownFunction(p) AS x", json!(null)),
    ] {
        let answer = same_gql(&modern, query, params.clone(), &options, &playground);
        assert_eq!(answer["ok"], false, "{query} {params}: {answer}");
    }
    // Parameters nested past the call text's bound are refused before anything runs.
    let too_deep = (0..130).fold(json!(1), |inner, _| json!([inner]));
    let answer = same_gql(
        &modern,
        "RETURN $x AS x",
        json!({ "x": too_deep }),
        &options,
        &playground,
    );
    assert!(
        answer["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("nest deeper")),
        "{answer}"
    );
}

#[test]
fn writes_commit_and_say_what_they_changed_like_the_call_text() {
    let options = RunOptions::default();
    for (query, params) in [
        (
            "INSERT (:person {name: $name, age: $age})",
            json!({"name": "ann", "age": 41}),
        ),
        (
            "MATCH (p:person {name: 'marko'}) SET p.age = $age RETURN p.age AS age",
            json!({"age": 30}),
        ),
        (
            "MATCH (p:person {name: 'vadas'}) DETACH DELETE p",
            json!(null),
        ),
        (
            "MATCH (a:person {name: 'marko'}), (b:software {name: 'lop'}) \
             INSERT (a)-[:likes {weight: $w}]->(b)",
            json!({"w": 0.5}),
        ),
        ("MATCH (p:person) RETURN p.name AS name", json!(null)),
    ] {
        let answer = same_gql(&modern, query, params, &options, &playground);
        assert_eq!(answer["ok"], true, "{query}: {answer}");
    }
}

#[test]
fn the_authorizer_decides_like_for_the_call_text() {
    let options = RunOptions::default();
    let reading = || crate::read_only_authorizer();
    let denied = same_gql(
        &modern,
        "INSERT (:city {name: 'Rome'})",
        json!(null),
        &options,
        &reading,
    );
    assert_eq!(denied["ok"], false, "{denied}");
    let read = same_gql(
        &modern,
        "MATCH (p:person) RETURN count(p) AS n",
        json!(null),
        &options,
        &reading,
    );
    assert_eq!(read["results"], json!([{"n": 4}]), "{read}");
    let policy = || crate::authorizer_for(false, Some(&AccessPolicy::read_only()));
    same_gql(
        &modern,
        "MATCH (p:person {name: 'marko'}) SET p.age = 1",
        json!(null),
        &options,
        &policy,
    );
}

#[test]
fn a_graph_that_refuses_writes_refuses_them_like_for_the_call_text() {
    let read_only = || {
        let mut s = modern();
        let graph = graphersal::prelude::Graph::new(graphersal::TraversalGraph::tinkerpop_modern());
        s.load_shared(Arc::new(graph), "modern", "sample")
            .expect("the shared graph");
        s.set_read_only_runs(true).expect("read-only runs");
        s
    };
    for query in [
        "MATCH (p:person) RETURN p.name AS name ORDER BY name",
        "INSERT (:city {name: 'Rome'})",
    ] {
        same_gql(
            &read_only,
            query,
            json!(null),
            &RunOptions::default(),
            &playground,
        );
    }
}

#[test]
fn presets_limits_and_ceilings_bound_the_client_path_like_the_call_text() {
    let options = RunOptions::default();
    let few_traversers = || {
        session_with(
            SessionPresets::new()
                .with_option("traversal.max_traversers", ElementProperty::from(2_i64)),
        )
    };
    let answer = same_gql(
        &few_traversers,
        "MATCH (p) RETURN p",
        json!(null),
        &options,
        &playground,
    );
    assert_eq!(answer["ok"], false, "{answer}");
    let capped = || {
        session_with(
            SessionPresets::new()
                .with_option("evaluationTimeout", ElementProperty::from(30_000_i64))
                .with_ceilings(true),
        )
    };
    same_gql(
        &capped,
        "MATCH (p:person) RETURN p.name AS n",
        json!(null),
        &options,
        &playground,
    );
    // The script limits bound the parameters as they bound the call text's literals.
    let small = || {
        session_with(
            SessionPresets::new().with_limits(
                ScriptLimits::default()
                    .with_max_array_size(3)
                    .with_max_map_size(2)
                    .with_max_string_size(32)
                    .with_max_value_depth(3),
            ),
        )
    };
    // Within the limits (Rhai's parser refuses a literal of exactly the limit's size, one
    // below it is within on both paths), and past the value-depth limit: equal answers.
    for value in [
        json!([1, 2]),
        json!({"a": 1}),
        json!([[1, 2]]),
        json!("x".repeat(30)),
        json!([["deep"]]),
        json!([[[["deeper"]]]]),
    ] {
        same_gql(
            &small,
            "RETURN $x AS x",
            json!({ "x": value }),
            &options,
            &playground,
        );
    }
    // Past a size limit: refused on both paths, nothing changed. The call text's refusal is a
    // Rhai syntax error about its literal, the client path's the limit's own error.
    for (query, params, limit) in [
        (
            "RETURN $x AS x",
            json!({ "x": [1, 2, 3, 4] }),
            "script.max_array_size",
        ),
        (
            "RETURN $x AS x",
            json!({ "x": [[1, 2, 3, 4]] }),
            "script.max_array_size",
        ),
        (
            "RETURN $x AS x",
            json!({ "x": {"a": 1, "b": 2, "c": 3} }),
            "script.max_map_size",
        ),
        (
            "RETURN $x AS x",
            json!({ "x": "x".repeat(33) }),
            "script.max_string_size",
        ),
        (
            "RETURN $x AS x",
            json!({ "x": [["x".repeat(33)]] }),
            "script.max_string_size",
        ),
        (
            "RETURN 'a much longer query text than the limit' AS x",
            json!(null),
            "script.max_string_size",
        ),
    ] {
        let cancel = CancelToken::new();
        let old = gql_via_call_text(
            &mut small(),
            query,
            &params,
            &options,
            playground(),
            &cancel,
        );
        let new = small().run_gql(query, &params, &options, playground(), &cancel);
        assert_eq!(old["ok"], false, "{old}");
        assert_eq!(new["ok"], false, "{new}");
        assert_eq!(
            (&old["mutated"], &old["changes"]),
            (&new["mutated"], &new["changes"])
        );
        assert!(
            new["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(limit)),
            "{new}"
        );
    }
}

#[test]
fn a_cancelled_call_runs_nothing_like_the_call_text() {
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let mut before = modern();
    let mut after = modern();
    let query = "INSERT (:city {name: 'Rome'})";
    let options = RunOptions::default();
    let old = gql_via_call_text(
        &mut before,
        query,
        &json!(null),
        &options,
        playground(),
        &cancelled,
    );
    let new =
        untyped_answer(after.run_gql(query, &json!(null), &options, playground(), &cancelled));
    assert_eq!(normalized(old), normalized(new.clone()));
    assert_eq!(new["ok"], false, "{new}");
    assert_eq!(graph_state(&mut before), graph_state(&mut after));
}

#[test]
fn the_profile_and_its_spelling_are_the_call_texts() {
    for options in [
        RunOptions {
            profile: true,
            ..RunOptions::default()
        },
        RunOptions {
            profile: true,
            profile_types: vec!["memory".to_string()],
            ..RunOptions::default()
        },
        RunOptions {
            profile: true,
            spelling: graphersal::exec::Spelling::Camel,
            ..RunOptions::default()
        },
    ] {
        let answer = same_gql(
            &modern,
            "MATCH (p:person) WHERE p.age > $min RETURN p.name AS n ORDER BY n",
            json!({"min": 28}),
            &options,
            &playground,
        );
        assert!(answer["profile"]["metrics"].is_array(), "{answer}");
        // A failing query answers its partial profile, a refused one `null`.
        same_gql(
            &modern,
            "MATCH (p:person) RETURN p.name / 0 AS x",
            json!(null),
            &options,
            &playground,
        );
        let refused = same_gql(&modern, "RETURN $x AS x", json!([1]), &options, &playground);
        assert!(refused.get("profile").is_none(), "{refused}");
    }
    let plain = same_gql(
        &modern,
        "RETURN 1 AS x",
        json!(null),
        &RunOptions::default(),
        &playground,
    );
    assert!(plain.get("profile").is_none(), "{plain}");
}

#[test]
fn the_evaluations_pinned_time_reaches_the_query_as_in_the_call_text() {
    let pinned = || {
        let mut s = modern();
        let at: graphersal::temporal::DateTime = "2026-10-15T12:00:00Z".parse().expect("a time");
        graphersal::script::pin_now(&mut s.engine, Some(at));
        s
    };
    let options = RunOptions::default();
    let answer = same_gql(
        &pinned,
        "RETURN datetime() AS now",
        json!(null),
        &options,
        &playground,
    );
    assert_eq!(answer["ok"], true, "{answer}");
    same_gql(
        &pinned,
        "INSERT (:event {at: datetime(), on: date()})",
        json!(null),
        &options,
        &playground,
    );
}

/// The saved queries of the GQL saved-query tests.
fn with_gql_queries() -> Session {
    let mut s = modern();
    for spec in [
        json!({
            "name": "older",
            "language": "gql",
            "params": [{"name": "min", "schema": {"type": "integer"}, "default": 30}],
            "body": "MATCH (p:person) WHERE p.age > $min RETURN p ORDER BY p.name",
        }),
        json!({
            "name": "named",
            "language": "gql",
            "params": [
                {"name": "name", "schema": {"type": "string"}},
                {"name": "tags", "schema": {"type": "array"}, "default": []},
            ],
            "body": "MATCH (p {name: $name}) RETURN p.name AS name, $tags AS tags",
        }),
        json!({
            "name": "add_person",
            "language": "gql",
            "params": [{"name": "name", "schema": {"type": "string"}}],
            "body": "INSERT (p:person {name: $name}) RETURN p.name AS name",
        }),
        json!({
            "name": "rhai_older",
            "params": [{"name": "age", "schema": {"type": "integer"}}],
            "body": "fn rhai_older(age) { g.v().has(\"age\", P.gt(age)).values(\"name\").order() }",
        }),
    ] {
        let answer = s.define_query(&spec);
        assert_eq!(answer["ok"], true, "{spec}: {answer}");
    }
    s
}

/// [`same_gql`] for a saved-query call.
fn same_query(
    setup: &dyn Fn() -> Session,
    name: &str,
    params: Value,
    authorizer: &dyn Fn() -> Arc<dyn Authorizer>,
) -> Value {
    let cancel = CancelToken::new();
    let mut before = setup();
    let mut after = setup();
    let old = query_via_call_text(&mut before, name, &params, authorizer(), &cancel);
    let new = untyped_answer(after.run_saved_query(name, &params, authorizer(), &cancel));
    assert_eq!(
        normalized(old.clone()),
        normalized(new.clone()),
        "query {name} params {params}\ncall text: {old}\nclient path: {new}"
    );
    assert_eq!(graph_state(&mut before), graph_state(&mut after), "{name}");
    new
}

#[test]
fn a_saved_gql_query_called_by_name_answers_like_its_call_text() {
    for (name, params) in [
        ("older", json!(null)),
        ("older", json!({"min": 28})),
        ("older", json!({"min": 28.5})),
        ("older", json!({"min": "28"})),
        ("older", json!({"min": 28, "other": 1})),
        ("older", json!({"zz": 1, "aa": 2})),
        ("older", json!([28])),
        ("named", json!({"name": "marko"})),
        ("named", json!({"name": "marko", "tags": [1, {"a": null}]})),
        ("named", json!({})),
        ("named", json!({"name": 5})),
        ("add_person", json!({"name": "ann"})),
        ("add_person", json!({})),
        ("rhai_older", json!({"age": 30})),
        ("nope", json!(null)),
    ] {
        same_query(&with_gql_queries, name, params, &playground);
    }
    let added = same_query(
        &with_gql_queries,
        "add_person",
        json!({"name": "ann"}),
        &playground,
    );
    assert_eq!(added["results"], json!([{"name": "ann"}]), "{added}");
    assert_eq!(added["mutated"], true, "{added}");
    assert_eq!(added["changes"]["data"], true, "{added}");
}

#[test]
fn a_saved_gql_query_meets_the_authorizer_like_its_call_text() {
    let reading = || crate::read_only_authorizer();
    let policy = || crate::authorizer_for(false, Some(&AccessPolicy::read_only()));
    let read_only_policy = || {
        crate::authorizer_for(
            true,
            Some(&AccessPolicy::allow_all().deny_resource(graphersal::auth::ResourceKind::File)),
        )
    };
    for authorizer in [
        &reading as &dyn Fn() -> Arc<dyn Authorizer>,
        &policy,
        &read_only_policy,
    ] {
        let denied = same_query(
            &with_gql_queries,
            "add_person",
            json!({"name": "ann"}),
            authorizer,
        );
        assert_eq!(denied["ok"], false, "{denied}");
        let read = same_query(&with_gql_queries, "older", json!({"min": 28}), authorizer);
        assert_eq!(read["ok"], true, "{read}");
    }
    // No `Execute` on the query: refused before its definition is read.
    let no_execute = || -> Arc<dyn Authorizer> {
        Arc::new(AccessPolicy::allow_all().deny(
            graphersal::auth::ActionKind::Execute,
            graphersal::auth::ResourceKind::Definition,
        ))
    };
    let refused = same_query(&with_gql_queries, "older", json!(null), &no_execute);
    assert_eq!(refused["ok"], false, "{refused}");
}

#[test]
fn a_saved_gql_query_counts_in_the_workload_statistics_like_its_call_text() {
    let mut before = with_gql_queries();
    let mut after = with_gql_queries();
    let cancel = CancelToken::new();
    for _ in 0..3 {
        query_via_call_text(
            &mut before,
            "older",
            &json!({"min": 28}),
            playground(),
            &cancel,
        );
        after.run_saved_query("older", &json!({"min": 28}), playground(), &cancel);
    }
    let saved = |s: &Session| -> Vec<Value> {
        let report = s.workload_report().expect("the workload report");
        let mut found = Vec::new();
        fn walk(value: &Value, found: &mut Vec<Value>) {
            match value {
                Value::String(text) if text == "saved:older" => found.push(value.clone()),
                Value::Object(map) => map.values().for_each(|v| walk(v, found)),
                Value::Array(items) => items.iter().for_each(|v| walk(v, found)),
                _ => {}
            }
        }
        walk(&report, &mut found);
        found
    };
    assert_eq!(saved(&before), saved(&after));
}

/// The timing harness of the client path (ANALYSIS-2026-12-03 section 2: the session's share of
/// a 10 000-row answer and of a one-row lookup): the engine alone, the former call-text path
/// (`run_for_api` plus the HTTP layer's serialization of its answer) and the client path, as
/// medians. Run it in release, by hand:
/// `cargo test --release -p graphersal-session --lib client_tests::timing -- --ignored --nocapture`.
#[test]
#[ignore = "timing harness, run by hand in release"]
fn timing_of_the_client_path_against_the_call_text() {
    if crate::skip_on_ci("timing") {
        return;
    }
    let mut s = modern();
    let answer = s.run_gql(
        "UNWIND range(1, 10000) AS i INSERT (:item {i: i, name: 'n' + toString(i)})",
        &json!(null),
        &RunOptions::default(),
        crate::playground_authorizer(),
        &CancelToken::new(),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    // The engine alone, on its own copy of the same data.
    let engine_graph = GraphSource::tinkerpop_modern();
    engine_graph
        .write()
        .traversal_mut()
        .gql("UNWIND range(1, 10000) AS i INSERT (:item {i: i, name: 'n' + toString(i)})")
        .iterate()
        .expect("the items");
    let median = |mut runs: Vec<f64>| {
        runs.sort_by(f64::total_cmp);
        runs[runs.len() / 2]
    };
    let time = |run: &mut dyn FnMut()| {
        for _ in 0..20 {
            run();
        }
        median(
            (0..60)
                .map(|_| {
                    let started = std::time::Instant::now();
                    run();
                    started.elapsed().as_secs_f64() * 1000.0
                })
                .collect(),
        )
    };
    for (what, query, params) in [
        (
            "10 000 rows (i, name)",
            "MATCH (n:item) RETURN n.i AS i, n.name AS name",
            json!(null),
        ),
        (
            "lookup by property",
            "MATCH (n:item {i: $i}) RETURN n.name AS name",
            json!({"i": 4242}),
        ),
        (
            "one row, no graph access (the fixed cost per call)",
            "RETURN $i AS i",
            json!({"i": 4242}),
        ),
        (
            "lookup by id",
            "MATCH (n) WHERE element_id(n) = $id RETURN n.name AS name",
            json!({"id": "1"}),
        ),
    ] {
        let options = RunOptions::default();
        let cancel = CancelToken::new();
        let rows: Vec<(CompactString, ElementProperty)> =
            crate::client::json_params(&params, "p").expect("params");
        let engine = time(&mut || {
            let rows = engine_graph
                .read()
                .traversal()
                .gql_with(query, rows.clone())
                .to_list()
                .expect("the rows");
            std::hint::black_box(rows);
        });
        let call_text = time(&mut || {
            let answer = gql_via_call_text(
                &mut s,
                query,
                &params,
                &options,
                crate::playground_authorizer(),
                &cancel,
            );
            std::hint::black_box(answer.to_string().into_bytes());
        });
        let client = time(&mut || {
            let text = s.run_gql_text(
                query,
                &params,
                &query_options_of(&options),
                crate::playground_authorizer(),
                &cancel,
            );
            std::hint::black_box(text.into_body().into_bytes());
        });
        println!(
            "{what}: engine (gql_with().to_list()) {engine:.3} ms, call text + serialization \
             {call_text:.3} ms, client path {client:.3} ms"
        );
    }
}

/// Every failure of an API run is answered with its code's status and its problem document
/// (stages A and D of the API fix): the class a host answers it with, never re-parsed from the
/// text.
#[test]
fn failures_are_answered_with_their_codes_status() {
    let mut s = modern();
    let cancel = CancelToken::new();
    let mut code_of = |query: &str, params: Value| {
        let answer = s.run_gql_text(
            query,
            &params,
            &QueryOptions::default(),
            crate::playground_authorizer(),
            &cancel,
        );
        let problem = answer.problem().expect("a failure").clone();
        assert_eq!(answer.status(), problem.status());
        let body = answer.to_value();
        assert_eq!(body["status"], problem.status(), "{body}");
        assert!(body.get("ok").is_none(), "{body}");
        (problem.code().code(), problem.status())
    };
    assert_eq!(code_of("MATCH (n RETRUN n", Value::Null), (1001, 400));
    assert_eq!(code_of("MATCH (n) RETURN m", Value::Null), (1003, 400));
    assert_eq!(code_of("RETURN $x", serde_json::json!([1])), (1004, 400));
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let answer = s.run_gql_text(
        "MATCH (n) RETURN n",
        &Value::Null,
        &QueryOptions::default(),
        crate::playground_authorizer(),
        &cancelled,
    );
    assert_eq!(answer.status(), 409);
    assert_eq!(answer.to_value()["code"], 6001);
}
