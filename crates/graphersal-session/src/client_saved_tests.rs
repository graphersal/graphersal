//! Differential tests of the client path for saved queries written in Rhai (perf wave 3 S1b):
//! `Session::run_saved_query` calls the query by name with the arguments as values
//! (`query_from_host`), runs a returned traversal natively and writes a computed value from the
//! script value straight to JSON; every answer equals, value for value, the answer of the call
//! text `g.query("name", #{..})` run through the engine (`run_for_api`, the former path), and the
//! graph after it is the same. JSON values are compared, not bytes; an error's `position` (into
//! the call text, which a client never wrote) is normalized away.

use super::*;
use crate::{RunOptions, Session, SessionPresets};
use graphersal::auth::{AccessPolicy, ActionKind, Authorizer, ResourceKind};
use graphersal::exec::CancelToken;
use std::sync::Arc;

fn modern() -> Session {
    let mut s = Session::with_presets(SessionPresets::new());
    s.load_sample("modern").expect("the modern sample");
    s
}

/// The answer of the saved-query call through its Rhai call text (the former path).
fn via_call_text(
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
/// an error, the timings of a profile (a body returning `profile()`).
/// The answer's `counters` and `commit_seq` are checked and taken out (`without_commit_fields`).
fn normalized(value: Value) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in ["duration_ns", "percent_duration", "timing"] {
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
    if let Some(results) = value.get_mut("results") {
        strip(results);
    }
    value
}

fn playground() -> Arc<dyn Authorizer> {
    crate::playground_authorizer()
}

/// Defines every spec on `s` (each must be accepted).
fn define(s: &mut Session, specs: &[Value]) {
    for spec in specs {
        let answer = s.define_query(spec);
        assert_eq!(answer["ok"], true, "{spec}: {answer}");
    }
}

/// A Rhai saved query `name(params..)` with `body` and the parameter list `params`.
fn rhai(name: &str, params: Value, body: &str) -> Value {
    let signature: Vec<&str> = params
        .as_array()
        .map(|params| {
            params
                .iter()
                .filter_map(|param| param["name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    json!({"name": name, "params": params,
           "body": format!("fn {name}({}) {{ {body} }}", signature.join(", "))})
}

/// The queries of the tests: bodies returning every kind of value, typed parameters of every
/// JSON type and of every date and time format, defaults, writes, nested calls, failures.
fn queries() -> Vec<Value> {
    let any = |name: &str| json!([{"name": name, "schema": {}}]);
    let typed = |ty: Value| json!([{"name": "x", "schema": ty}]);
    let mut specs = vec![
        // Traversals, not run by the body.
        rhai(
            "names",
            json!([]),
            r#"g.v().has_label("person").values("name").order()"#,
        ),
        rhai("vertices", json!([]), "g.v()"),
        rhai("edges", json!([]), "g.e()"),
        rhai("paths", json!([]), r#"g.v(1).out().out().path()"#),
        rhai("value_maps", json!([]), "g.v().value_map()"),
        rhai("element_maps", json!([]), "g.e().element_map()"),
        rhai(
            "grouped",
            json!([]),
            "g.v().group().by(T.label).by(__.count())",
        ),
        rhai(
            "projected",
            json!([]),
            r#"g.v().has_label("person").project("n", "a").by("name").by("age").order().by("n")"#,
        ),
        rhai(
            "empty_traversal",
            json!([]),
            r#"g.v().has("name", "nobody")"#,
        ),
        rhai("injected", any("x"), "g.inject(x)"),
        rhai(
            "failing_traversal",
            json!([]),
            r#"g.v().values("name").as_number(GType.LONG)"#,
        ),
        // Values the body computes.
        rhai(
            "listed",
            json!([]),
            r#"g.v().has_label("person").values("name").order().to_list()"#,
        ),
        rhai("first", json!([]), r#"g.v(1).values("name").next()"#),
        rhai("vertex_list", json!([]), "g.v().to_list()"),
        rhai(
            "edge_value",
            json!([]),
            r#"g.v(1).out_e("knows").order().by(T.id).next()"#,
        ),
        rhai("path_list", json!([]), "g.v(1).out().path().to_list()"),
        rhai(
            "a_map",
            json!([]),
            r#"#{b: 1, a: [1, 2.5, "x", (), #{c: true}], "odd key": -0.0}"#,
        ),
        rhai(
            "a_list",
            json!([]),
            r#"[1, "two", 3.0, [4], #{five: 5}, ()]"#,
        ),
        rhai("an_int", json!([]), "42"),
        rhai("a_float", json!([]), "2.5"),
        rhai("a_whole_float", json!([]), "3.0"),
        rhai("a_string", json!([]), r#""line\none \"quoted\"""#),
        rhai("a_bool", json!([]), "true"),
        rhai("a_char", json!([]), "'c'"),
        rhai("nothing", json!([]), "()"),
        rhai("empty_list", json!([]), "[]"),
        rhai(
            "non_finite",
            json!([]),
            "[0.0 / 0.0, 1.0 / 0.0, #{x: -1.0 / 0.0}]",
        ),
        rhai(
            "a_uuid",
            json!([]),
            r#"UUID.from_string("8f9b6a54-0b4e-4b1c-9d2a-5a0f5c1e2d3b")"#,
        ),
        rhai(
            "dates_returned",
            json!([]),
            r#"[date("2024-03-02"), duration("PT5M")]"#,
        ),
        rhai(
            "mixed",
            json!([]),
            r#"[g.v(1).next(), #{e: g.v(1).out_e("knows").order().by(T.id).next()}, g.v().count()]"#,
        ),
        rhai("tokens", json!([]), "[Direction.OUT, T.id]"),
        rhai(
            "too_deep",
            json!([]),
            "let x = 1; for i in 0..200 { x = [x]; } x",
        ),
        // Values that only the playground's classification knows.
        rhai("the_graph", json!([]), "g"),
        rhai(
            "profiled",
            json!([]),
            r#"g.v().has_label("person").count().profile()"#,
        ),
        rhai(
            "executed",
            json!([]),
            r#"g.v().values("name").order().execute()"#,
        ),
        rhai("the_schema", json!([]), "g.infer_schema()"),
        rhai("as_json", json!([]), r#"g.v(1).values("name").to_json()"#),
        rhai(
            "as_table",
            json!([]),
            r#"g.v().values("name").order().to_table()"#,
        ),
        // Typed parameters.
        rhai("echo", any("x"), "x"),
        rhai("echo_list", any("x"), "[x, type_of(x)]"),
        rhai(
            "an_integer",
            typed(json!({"type": "integer"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "a_number",
            typed(json!({"type": "number"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "a_text",
            typed(json!({"type": "string"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "a_flag",
            typed(json!({"type": "boolean"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "an_array",
            typed(json!({"type": "array"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "an_object",
            typed(json!({"type": "object"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "a_nullable",
            typed(json!({"type": ["integer", "null"]})),
            "[x, type_of(x)]",
        ),
        rhai(
            "a_uuid_param",
            typed(json!({"type": "string", "format": "uuid"})),
            "[x, type_of(x)]",
        ),
        rhai(
            "bounded",
            typed(json!({"type": "integer", "minimum": 0, "maximum": 10})),
            "x",
        ),
        rhai(
            "older",
            json!([{"name": "age", "schema": {"type": "integer"}, "default": 30},
                   {"name": "label", "schema": {"type": "string"}, "default": "person"}]),
            r#"g.v().has_label(label).has("age", P.gt(age)).values("name").order()"#,
        ),
        // Writes, a nested call, failures.
        rhai(
            "add_person",
            json!([{"name": "name", "schema": {"type": "string"}}]),
            r#"g.add_v("person").property("name", name).values("name")"#,
        ),
        rhai(
            "add_and_count",
            json!([{"name": "name", "schema": {"type": "string"}}]),
            r#"g.add_v("person").property("name", name).iterate(); g.v().count().next()"#,
        ),
        rhai(
            "add_then_fail",
            json!([{"name": "name", "schema": {"type": "string"}}]),
            r#"g.add_v("person").property("name", name).iterate(); throw "after the write""#,
        ),
        rhai("calls_older", json!([]), r#"g.query("older", #{age: 29})"#),
        rhai("throws", json!([]), r#"throw "on purpose""#),
        rhai("bad_index", json!([]), "let a = [1]; a[5]"),
    ];
    for (format, _) in DATE_FORMATS {
        specs.push(rhai(
            &format!("a_{}", format.replace('-', "_")),
            typed(json!({"type": "string", "format": format})),
            "[x, type_of(x)]",
        ));
    }
    specs
}

/// Every date and time format of a parameter schema, with a value of its text.
const DATE_FORMATS: [(&str, &str); 6] = [
    ("date", "2024-03-02"),
    ("date-time", "2024-05-01T09:30:00+02:00"),
    ("local-date-time", "2024-05-01T09:30:00"),
    ("time", "09:30:00"),
    ("offset-time", "09:30:00+02:00"),
    ("duration", "P1Y2M3DT4H"),
];

fn with_queries() -> Session {
    let mut s = modern();
    define(&mut s, &queries());
    s
}

/// Runs one saved-query call on two fresh sessions, through the call text and through the
/// client path, and asserts equal answers and equal graphs after; answers the client path's.
fn same(name: &str, params: Value, authorizer: &dyn Fn() -> Arc<dyn Authorizer>) -> Value {
    let cancel = CancelToken::new();
    let mut before = with_queries();
    let mut after = with_queries();
    let old = via_call_text(&mut before, name, &params, authorizer(), &cancel);
    let new = untyped_answer(after.run_saved_query(name, &params, authorizer(), &cancel));
    assert_eq!(
        normalized(old.clone()),
        normalized(new.clone()),
        "query {name} params {params}\ncall text: {old}\nclient path: {new}"
    );
    assert_eq!(
        before.save_graphson().expect("saved"),
        after.save_graphson().expect("saved"),
        "{name}"
    );
    new
}

#[test]
fn every_kind_of_returned_value_answers_like_the_call_text() {
    let mut names: Vec<String> = queries()
        .iter()
        .map(|spec| spec["name"].as_str().expect("a name").to_string())
        .collect();
    names.push("nope".to_string());
    for name in &names {
        same(name, json!(null), &playground);
    }
    // Spot checks of what the answers hold.
    let names = same("names", json!(null), &playground);
    assert_eq!(
        names["results"],
        json!(["josh", "marko", "peter", "vadas"]),
        "{names}"
    );
    let vertices = same("vertices", json!(null), &playground);
    assert_eq!(vertices["results"].as_array().map(Vec::len), Some(6));
    assert_eq!(vertices["results"][0]["label"], "person", "{vertices}");
    let a_map = same("a_map", json!(null), &playground);
    assert_eq!(a_map["results"][0]["a"][4], json!({"c": true}), "{a_map}");
    let nothing = same("nothing", json!(null), &playground);
    assert_eq!(nothing["results"], json!([]), "{nothing}");
    assert_eq!(
        same("an_int", json!(null), &playground)["results"],
        json!([42])
    );
    let non_finite = same("non_finite", json!(null), &playground);
    assert_eq!(
        non_finite["results"][0],
        json!({"@type": "g:Double", "@value": "NaN"}),
        "{non_finite}"
    );
    let failed = same("failing_traversal", json!(null), &playground);
    assert_eq!(failed["ok"], false, "{failed}");
    let deep = same("too_deep", json!(null), &playground);
    assert_eq!(deep["ok"], false, "{deep}");
    let unknown = same("nope", json!(null), &playground);
    assert_eq!(unknown["ok"], false, "{unknown}");
}

#[test]
fn typed_arguments_of_every_json_type_answer_like_the_call_text() {
    let values = [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-17),
        json!(i64::MAX),
        json!(i64::MIN),
        json!(2.5),
        json!(-0.0),
        json!(1e300),
        json!(""),
        json!("text \"quoted\" \\ \n\t ünïcødé"),
        json!("2024-03-02"),
        json!("8f9b6a54-0b4e-4b1c-9d2a-5a0f5c1e2d3b"),
        json!([]),
        json!([1, "two", null, [3.5], {"k": false}]),
        json!({}),
        json!({"z": 1, "a": {"nested": [1, 2]}, "odd key": null}),
    ];
    for name in [
        "echo",
        "echo_list",
        "injected",
        "an_integer",
        "a_number",
        "a_text",
        "a_flag",
        "an_array",
        "an_object",
        "a_nullable",
        "a_uuid_param",
        "bounded",
    ] {
        for value in &values {
            same(name, json!({ "x": value }), &playground);
        }
        // An integer beyond the int64 range is refused (typed encoding: never turned into a
        // float; the call text made it a float).
        let refused = with_queries().run_saved_query(
            name,
            &json!({ "x": u64::MAX }),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(refused["ok"], false, "{name}: {refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("outside the int64 range")),
            "{name}: {refused}"
        );
    }
    // Every date and time format: its text is coerced to the temporal value the body gets.
    for (format, text) in DATE_FORMATS {
        let name = format!("a_{}", format.replace('-', "_"));
        let answer = same(&name, json!({ "x": text }), &playground);
        assert_eq!(answer["ok"], true, "{name}: {answer}");
        assert_ne!(answer["results"][1], "string", "{name}: {answer}");
        for (_, other) in DATE_FORMATS {
            same(&name, json!({ "x": other }), &playground);
        }
        same(&name, json!({"x": 5}), &playground);
        same(&name, json!({"x": "not a date"}), &playground);
    }
    let date = same("a_date", json!({"x": "2024-03-02"}), &playground);
    assert_eq!(date["results"], json!(["2024-03-02", "date"]), "{date}");
}

#[test]
fn defaults_and_missing_unknown_or_wrong_arguments_answer_like_the_call_text() {
    for params in [
        json!(null),
        json!({}),
        json!({"age": 29}),
        json!({"age": 29, "label": "software"}),
        json!({"label": "person"}),
        json!({"age": "29"}),
        json!({"age": 29.5}),
        json!({"age": null}),
        json!({"age": 29, "other": 1}),
        json!({"zz": 1, "aa": 2}),
        json!([29]),
        json!("29"),
        json!(29),
    ] {
        same("older", params, &playground);
    }
    for params in [json!(null), json!({}), json!({"name": 5}), json!({"x": 1})] {
        same("add_person", params, &playground);
    }
    for params in [json!({"x": -1}), json!({"x": 11}), json!({"x": 10})] {
        same("bounded", params, &playground);
    }
    let refused = same("older", json!({"age": "29"}), &playground);
    assert_eq!(refused["ok"], false, "{refused}");
    let unknown = same("older", json!({"years": 29}), &playground);
    assert_eq!(unknown["ok"], false, "{unknown}");
    let missing = same("add_person", json!(null), &playground);
    assert_eq!(missing["ok"], false, "{missing}");
}

#[test]
fn writes_commit_or_roll_back_like_the_call_text() {
    let added = same("add_person", json!({"name": "ann"}), &playground);
    assert_eq!(added["results"], json!(["ann"]), "{added}");
    assert_eq!(added["mutated"], true, "{added}");
    assert_eq!(added["changes"]["data"], true, "{added}");
    let counted = same("add_and_count", json!({"name": "bob"}), &playground);
    assert_eq!(counted["results"], json!([7]), "{counted}");
    let failed = same("add_then_fail", json!({"name": "eve"}), &playground);
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["mutated"], false, "{failed}");
    same("calls_older", json!(null), &playground);
}

#[test]
fn the_authorizer_and_read_only_requests_decide_like_for_the_call_text() {
    let reading = || crate::read_only_authorizer();
    let policy = || crate::authorizer_for(false, Some(&AccessPolicy::read_only()));
    let read_only_policy = || {
        crate::authorizer_for(
            true,
            Some(&AccessPolicy::allow_all().deny_resource(ResourceKind::File)),
        )
    };
    for authorizer in [
        &reading as &dyn Fn() -> Arc<dyn Authorizer>,
        &policy,
        &read_only_policy,
    ] {
        let denied = same("add_person", json!({"name": "ann"}), authorizer);
        assert_eq!(denied["ok"], false, "{denied}");
        assert_eq!(denied["mutated"], false, "{denied}");
        let read = same("older", json!({"age": 28}), authorizer);
        assert_eq!(read["ok"], true, "{read}");
        same("vertices", json!(null), authorizer);
        same("calls_older", json!(null), authorizer);
    }
    // No `Execute` on the query: refused before its definition is read.
    let no_execute = || -> Arc<dyn Authorizer> {
        Arc::new(AccessPolicy::allow_all().deny(ActionKind::Execute, ResourceKind::Definition))
    };
    for name in ["older", "names", "nope"] {
        let refused = same(name, json!(null), &no_execute);
        assert_eq!(refused["ok"], false, "{refused}");
    }
}

#[test]
fn a_cancelled_call_runs_nothing_like_the_call_text() {
    let cancel = CancelToken::new();
    cancel.cancel();
    let mut before = with_queries();
    let mut after = with_queries();
    let old = via_call_text(
        &mut before,
        "add_person",
        &json!({"name": "x"}),
        playground(),
        &cancel,
    );
    let new = untyped_answer(after.run_saved_query(
        "add_person",
        &json!({"name": "x"}),
        playground(),
        &cancel,
    ));
    assert_eq!(normalized(old), normalized(new.clone()));
    assert_eq!(new["ok"], false, "{new}");
    assert_eq!(after.graph.vertex_count().expect("count"), 6);
}

#[test]
fn rhai_saved_queries_count_in_the_workload_statistics_like_their_call_text() {
    // Workload statistics need a store: the sample in a memory store.
    let counted = || {
        let mut s = Session::with_presets(SessionPresets::new());
        s.set_memory_stores(true);
        s.load_sample("modern").expect("the modern sample");
        define(&mut s, &queries());
        s
    };
    let mut before = counted();
    let mut after = counted();
    let cancel = CancelToken::new();
    for (name, params) in [
        ("older", json!({"age": 28})),
        ("older", json!({"age": 28})),
        ("names", json!(null)),
        ("an_int", json!(null)),
        ("throws", json!(null)),
        ("older", json!({"age": "x"})),
        ("add_person", json!({"name": "ann"})),
    ] {
        via_call_text(&mut before, name, &params, playground(), &cancel);
        after.run_saved_query(name, &params, playground(), &cancel);
    }
    // Every query series (the saved queries' `saved:<name>` and the plans their traversals
    // ran) with its channel and the counters of the last hour, timings left out.
    let series = |s: &Session| -> Vec<Value> {
        let report = s.workload_report().expect("the workload report");
        let mut rows: Vec<Value> = report["queries"]
            .as_array()
            .expect("query rows")
            .iter()
            .map(|row| {
                let hour = &row["last_hour"];
                json!([
                    row["query"],
                    row["channel"],
                    hour["count"],
                    hour["failed"],
                    hour["items"]
                ])
            })
            .collect();
        rows.sort_by_key(|row| row.to_string());
        rows
    };
    let (old, new) = (series(&before), series(&after));
    assert!(
        new.iter()
            .any(|row| row[0] == "saved:older" && row[2] == 3 && row[3] == 1),
        "{new:?}"
    );
    assert_eq!(old, new);
}

/// Many calls one after another on ONE session per path (the compiled-body cache warm, the
/// catalog changing in between): every answer equal, the graphs equal at the end.
#[test]
fn a_long_mixed_sequence_of_calls_answers_like_the_call_text() {
    let mut before = with_queries();
    let mut after = with_queries();
    let cancel = CancelToken::new();
    let calls: Vec<(&str, Value)> = vec![
        ("older", json!({"age": 28})),
        ("add_person", json!({"name": "ann"})),
        ("names", json!(null)),
        ("older", json!(null)),
        ("add_and_count", json!({"name": "bob"})),
        ("vertices", json!(null)),
        ("add_then_fail", json!({"name": "eve"})),
        ("names", json!(null)),
        ("echo_list", json!({"x": {"a": [1, 2]}})),
        ("calls_older", json!(null)),
        ("a_date", json!({"x": "2024-03-02"})),
        ("paths", json!(null)),
    ];
    for round in 0..3 {
        for (name, params) in &calls {
            let old = via_call_text(&mut before, name, params, playground(), &cancel);
            let new = untyped_answer(after.run_saved_query(name, params, playground(), &cancel));
            assert_eq!(
                normalized(old.clone()),
                normalized(new.clone()),
                "round {round} {name} {params}\ncall text: {old}\nclient path: {new}"
            );
        }
        // Redefine a query between the rounds: the next calls meet the new definition.
        let mut spec = rhai(
            "older",
            json!([{"name": "age", "schema": {"type": "integer"}, "default": 30 + round},
                   {"name": "label", "schema": {"type": "string"}, "default": "person"}]),
            r#"g.v().has_label(label).has("age", P.gte(age)).values("name").order()"#,
        );
        spec["replaces"] = json!("older");
        define(&mut before, std::slice::from_ref(&spec));
        define(&mut after, std::slice::from_ref(&spec));
    }
    assert_eq!(
        before.save_graphson().expect("saved"),
        after.save_graphson().expect("saved")
    );
}

/// The timing harness of a Rhai saved query called by name: a one-row lookup and a 10 000-row
/// answer, through the former call text (`run_for_api` plus the HTTP layer's serialization of
/// its answer) and the client path, as medians. Run it in release, by hand:
/// `cargo test --release -p graphersal-session --lib client_saved_tests::timing -- --ignored --nocapture`.
#[test]
#[ignore = "timing harness, run by hand in release"]
fn timing_of_a_rhai_saved_query_against_the_call_text() {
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
    let index = s.execute(
        r#"g.create_index(#{label: "item", key: "i"})"#,
        &RunOptions::default(),
    );
    assert!(index.contains("\"ok\":true"), "{index}");
    define(
        &mut s,
        &[
            rhai(
                "lookup",
                json!([{"name": "i", "schema": {"type": "integer"}}]),
                r#"g.v().has("item", "i", i).values("name")"#,
            ),
            rhai(
                "rows",
                json!([]),
                r#"g.v().has_label("item").project("i", "name").by("i").by("name")"#,
            ),
            rhai(
                "rows_listed",
                json!([]),
                r#"g.v().has_label("item").project("i", "name").by("i").by("name").to_list()"#,
            ),
            rhai(
                "constant",
                json!([{"name": "i", "schema": {"type": "integer"}}]),
                "i",
            ),
        ],
    );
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
    for (what, name, params) in [
        (
            "one value, no graph access (the fixed cost per call)",
            "constant",
            json!({"i": 4242}),
        ),
        ("lookup by indexed property", "lookup", json!({"i": 4242})),
        (
            "10 000 rows (i, name), traversal returned",
            "rows",
            json!(null),
        ),
        (
            "10 000 rows (i, name), to_list() in the body",
            "rows_listed",
            json!(null),
        ),
    ] {
        let cancel = CancelToken::new();
        let old = via_call_text(&mut s, name, &params, playground(), &cancel);
        let new = s.run_saved_query(name, &params, playground(), &cancel);
        assert_eq!(normalized(old), normalized(new.clone()), "{name}");
        assert_eq!(new["ok"], true, "{new}");
        let call_text = time(&mut || {
            let answer = via_call_text(&mut s, name, &params, playground(), &cancel);
            std::hint::black_box(answer.to_string().into_bytes());
        });
        let client = time(&mut || {
            let text = s.run_saved_query_text(
                name,
                &params,
                &QueryOptions::default(),
                playground(),
                &cancel,
            );
            std::hint::black_box(text.into_body().into_bytes());
        });
        println!("{what}: call text + serialization {call_text:.3} ms, client path {client:.3} ms");
    }
}
