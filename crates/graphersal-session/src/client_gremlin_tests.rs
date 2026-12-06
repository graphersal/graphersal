//! Tests of `Session::run_gremlin_text` (perf wave 3 S2, `POST /api/v1/gremlin`): a Gremlin text
//! with its JSON parameters bound as script variables (and as the map `params`), run on the
//! client path. Each answer is compared, value for value, with the oracle: the same text after
//! one `let` statement per parameter (the value written as a Rhai literal) run through the
//! engine as `POST /api/ui/execute` runs a script (`run_for_api`), on a fresh session each, and the
//! graphs after both are compared too. JSON values are compared, not bytes; an error's
//! `position` (the oracle's text is longer) and a profile's timings are normalized away.
//! Beside the oracle: values injected as code stay data, names a parameter may not take, limits,
//! cancel, the authorizer, the profile, writes, and the cache of compiled scripts (counted
//! through its `trace` event).

use super::*;
use crate::{RunOptions, Session, SessionPresets};
use graphersal::auth::{AccessPolicy, ActionKind, Authorizer, ResourceKind};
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

/// The `counters` of an answer that committed nothing.
fn zero_counters() -> Value {
    json!({"vertices_created": 0, "vertices_deleted": 0, "edges_created": 0,
           "edges_deleted": 0, "properties_set": 0, "labels_changed": 0})
}

fn playground() -> Arc<dyn Authorizer> {
    crate::playground_authorizer()
}

/// The client path's answer in the legacy test form (`legacy_answer`), its results plain value
/// JSON (`untyped_answer`).
fn gremlin(
    s: &mut Session,
    query: &str,
    params: &Value,
    options: &RunOptions,
    authorizer: Arc<dyn Authorizer>,
    cancel: &CancelToken,
) -> Value {
    untyped_answer(legacy_answer(s.run_gremlin_text(
        query,
        params,
        &query_options_of(options),
        authorizer,
        cancel,
    )))
}

/// The oracle: `let name = <literal>;` per parameter and `let params = #{..};` before the text,
/// run as `POST /api/ui/execute` runs a script.
fn via_let_statements(
    s: &mut Session,
    query: &str,
    params: &Value,
    options: &RunOptions,
    authorizer: Arc<dyn Authorizer>,
    cancel: &CancelToken,
) -> Value {
    let mut script = String::new();
    if let Value::Object(map) = params {
        for (name, value) in map {
            script.push_str("let ");
            script.push_str(name);
            script.push_str(" = ");
            rhai_literal(value, 1, &mut script).expect("a literal");
            script.push_str("; ");
        }
    }
    script.push_str("let params = ");
    rhai_literal(
        &match params {
            Value::Null => json!({}),
            other => other.clone(),
        },
        0,
        &mut script,
    )
    .expect("a literal");
    script.push_str("; ");
    script.push_str(query);
    s.run_for_api(&script, options, authorizer, cancel, || {
        "the Gremlin query failed".to_string()
    })
}

/// `value` without what may differ between the paths and runs: an error's `position`, the
/// timings and memory figures of a profile.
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
        // The oracle's text is longer than the client's: a position named in a message
        // (`(line 1, position 23)`) differs by the `let` statements' length.
        for key in ["message", "diagnostic"] {
            if let Some(Value::String(text)) = error.get_mut(key) {
                *text = without_text_positions(text);
            }
        }
    }
    if let Some(profile) = value.get_mut("profile") {
        strip(profile);
    }
    value
}

/// `text` with every `(line N, position M)` cut.
fn without_text_positions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(" (line ") {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        match tail.find(')') {
            Some(end) if tail[..end].contains(", position ") => rest = &tail[end + 1..],
            _ => {
                out.push_str(" (line ");
                rest = &tail[" (line ".len()..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The whole graph as data.
fn graph_state(s: &mut Session) -> Value {
    s.save_graphson().expect("the graph is saved")
}

/// One text on two fresh sessions built by `setup`, through the oracle and through the client
/// path: equal answers and equal graphs after; answers the client path's.
fn same(
    setup: &dyn Fn() -> Session,
    query: &str,
    params: Value,
    options: &RunOptions,
    authorizer: &dyn Fn() -> Arc<dyn Authorizer>,
) -> Value {
    let cancel = CancelToken::new();
    let mut before = setup();
    let mut after = setup();
    let old = via_let_statements(&mut before, query, &params, options, authorizer(), &cancel);
    let new = gremlin(&mut after, query, &params, options, authorizer(), &cancel);
    assert_eq!(
        normalized(old.clone()),
        normalized(new.clone()),
        "query {query} params {params}\nlet statements: {old}\nclient path: {new}"
    );
    assert_eq!(graph_state(&mut before), graph_state(&mut after), "{query}");
    new
}

#[test]
fn every_json_parameter_type_is_bound_as_its_typed_value() {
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
        json!("03/02/2024"),
        json!("2024-03-02T10:00:00Z"),
        json!("4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e"),
        json!("10.0.0.1"),
        json!([]),
        json!([1, "a", null, [2.5, false], {"x": 1}]),
        json!({}),
        json!({"b": 1, "a": [true, {"z": null}], "with space": "v", "1x": 2}),
        deep,
    ];
    for value in cases {
        // The value itself, its script type, and the value as `params.x`.
        let answer = same(
            &modern,
            "[x, type_of(x), params.x]",
            json!({ "x": value.clone() }),
            &RunOptions::default(),
            &playground,
        );
        assert_eq!(answer["ok"], true, "{value}: {answer}");
    }
    // An integer beyond the int64 range is refused (typed encoding: never turned into a float;
    // the script made it a float).
    let refused = gremlin(
        &mut modern(),
        "x",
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
    // The types as the client sees them: an integer stays an integer, a float a float, a string
    // that looks like a date, a uuid or an address stays a string.
    let mut s = modern();
    let typed = gremlin(
        &mut s,
        "[type_of(i), type_of(f), type_of(d), type_of(u), type_of(l), type_of(m), type_of(n), \
          type_of(big)]",
        &json!({"i": 5, "f": 2.5, "d": "2024-03-02", "u": "4b6f3c1e-8a0b-4b5c-9d4e-1f2a3b4c5d6e",
                "l": [1], "m": {"a": 1}, "n": null, "big": u64::MAX as f64}),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(
        typed["results"],
        json!([
            "i64", "f64", "string", "string", "array", "map", "()", "f64"
        ]),
        "{typed}"
    );
    // The i64 bounds (the oracle cannot write i64::MIN as one literal).
    let bounds = gremlin(
        &mut s,
        "[lo, hi, lo - 0, hi - 0]",
        &json!({"lo": i64::MIN, "hi": i64::MAX}),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(
        bounds["results"],
        json!([i64::MIN, i64::MAX, i64::MIN, i64::MAX]),
        "{bounds}"
    );
    // Several parameters, unused ones, none.
    same(
        &modern,
        "[b, a]",
        json!({"a": 1, "b": "two", "unused": [3]}),
        &RunOptions::default(),
        &playground,
    );
    for params in [json!(null), json!({})] {
        let answer = same(
            &modern,
            "g.v().has_label(\"person\").count()",
            params,
            &RunOptions::default(),
            &playground,
        );
        assert_eq!(answer["results"], json!([4]), "{answer}");
    }
}

#[test]
fn parameters_reach_traversals_and_their_rows_are_written_like_the_scripts() {
    for (query, params) in [
        (
            "g.V().has(\"person\", \"name\", who).values(\"age\")",
            json!({"who": "marko"}),
        ),
        (
            "g.v().has(\"age\", P.gt(min)).values(\"name\").order()",
            json!({"min": 28}),
        ),
        (
            "g.v().has(\"age\", P.within(ages)).value_map(\"name\", \"age\")",
            json!({"ages": [27, 32]}),
        ),
        (
            "g.v().has(\"name\", who).out(\"knows\").out(\"created\").dedup().count()",
            json!({"who": "marko"}),
        ),
        (
            "g.v().has(\"name\", who).out_e().as(\"e\").in_v().path()",
            json!({"who": "marko"}),
        ),
        (
            "g.v().has(\"name\", who).values(\"name\").to_list()",
            json!({"who": "josh"}),
        ),
        ("g.v().has(\"name\", who).next()", json!({"who": "josh"})),
        (
            "let n = g.v().has(\"age\", P.gt(min)).count().next(); #{n: n, of: params}",
            json!({"min": 30}),
        ),
        (
            "g.v().has(\"name\", who).values(\"age\")",
            json!({"who": "nobody"}),
        ),
        ("g.inject(0.0 / 0.0, 1.0 / 0.0, x)", json!({"x": -1.5})),
    ] {
        let answer = same(&modern, query, params, &RunOptions::default(), &playground);
        assert_eq!(answer["ok"], true, "{query}: {answer}");
    }
    let mut s = modern();
    let ages = gremlin(
        &mut s,
        "g.V().has(\"person\", \"name\", who).values(\"age\")",
        &json!({"who": "marko"}),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(
        ages,
        json!({"ok": true, "results": [29], "mutated": false,
               "changes": {"data": false, "schema": false, "definitions": false},
               "counters": zero_counters(), "commit_seq": null})
    );
}

#[test]
fn a_value_written_as_code_stays_data() {
    let attempts = [
        "\"); g.v().drop(); //",
        "\"); g.v().drop().iterate(); \"",
        "x\" + g.v().drop().iterate() + \"",
        "`${g.v().drop().iterate()}`",
        "'); g.v().drop(); //",
        "#{a: g.v().drop()}",
        "}}; g.v().drop(); {{",
        "\\\"); g.v().drop(); //",
        "\u{0}\"); g.v().drop(); //",
        "MATCH (n) DETACH DELETE n",
    ];
    for attempt in attempts {
        let mut s = modern();
        let before = graph_state(&mut s);
        let answer = gremlin(
            &mut s,
            "[x, g.v().has(\"name\", x).count().next(), params.x]",
            &json!({ "x": attempt }),
            &RunOptions::default(),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(
            answer,
            json!({"ok": true, "results": [attempt, 0, attempt], "mutated": false,
                   "changes": {"data": false, "schema": false, "definitions": false},
                   "counters": zero_counters(), "commit_seq": null}),
            "{attempt}"
        );
        assert_eq!(graph_state(&mut s), before, "{attempt}");
        // Nested in a list or a map, and as a property value written by the text: data too.
        let written = gremlin(
            &mut s,
            "g.add_v(\"note\").property(\"text\", x[0]).property(\"other\", m.k).values(\"text\")",
            &json!({ "x": [attempt], "m": {"k": attempt} }),
            &RunOptions::default(),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(written["results"], json!([attempt]), "{attempt}: {written}");
        let count = gremlin(
            &mut s,
            "g.v().count()",
            &json!(null),
            &RunOptions::default(),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(count["results"], json!([7]), "{attempt}: {count}");
    }
}

#[test]
fn names_a_parameter_may_not_take_are_refused_before_anything_runs() {
    for name in ["g", "__", "P", "params", "T", "1x", "with space", "", "a-b"] {
        let mut s = modern();
        let before = graph_state(&mut s);
        let answer = gremlin(
            &mut s,
            "g.add_v(\"city\")",
            &json!({ name: 1 }),
            &RunOptions::default(),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(answer["ok"], false, "{name}: {answer}");
        assert_eq!(answer["mutated"], false, "{name}: {answer}");
        let message = answer["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("parameter"), "{name}: {answer}");
        assert_eq!(graph_state(&mut s), before, "{name}");
    }
    // `first`, `hour`, ... are no globals a parameter may not shadow.
    let mut s = modern();
    let answer = gremlin(
        &mut s,
        "[first, hour]",
        &json!({"first": 1, "hour": "h"}),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(answer["results"], json!([1, "h"]), "{answer}");
    // Not an object.
    for params in [json!([1]), json!("x"), json!(5), json!(true)] {
        let answer = gremlin(
            &mut s,
            "1",
            &params,
            &RunOptions::default(),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(answer["ok"], false, "{params}: {answer}");
        assert!(
            answer["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("the parameters of a Gremlin query")),
            "{answer}"
        );
    }
}

#[test]
fn parse_and_runtime_errors_are_the_scripts() {
    for (query, params) in [
        ("g.v(.", json!(null)),
        ("g.v().has(\"name\", who", json!({"who": "marko"})),
        ("let = 5;", json!(null)),
        ("missing_variable + 1", json!(null)),
        ("g.v().no_such_step()", json!(null)),
        ("g.v().values(\"name\").math(\"_ / 0\").next()", json!(null)),
        ("throw \"stop\"", json!(null)),
        ("x / 0", json!({"x": 1})),
        (
            "g.add_v(\"city\").property(\"name\", n).next(); throw \"after the write\"",
            json!({"n": "Rome"}),
        ),
    ] {
        let answer = same(
            &modern,
            query,
            params.clone(),
            &RunOptions::default(),
            &playground,
        );
        assert_eq!(answer["ok"], false, "{query} {params}: {answer}");
        assert!(answer["error"]["message"].is_string(), "{answer}");
    }
    // A position is one in the client's own text.
    let mut s = modern();
    let answer = gremlin(
        &mut s,
        "g.v(.",
        &json!(null),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(
        answer["error"]["message"], "Syntax error: Unexpected '.' (line 1, position 5)",
        "{answer}"
    );
    assert_eq!(answer["error"]["position"], json!({"line": 1, "column": 5}));
}

#[test]
fn writes_commit_and_say_what_they_changed_and_a_failure_rolls_them_back() {
    let options = RunOptions::default();
    for (query, params) in [
        (
            "g.add_v(\"city\").property(\"name\", n).property(\"size\", size)",
            json!({"n": "Rome", "size": 2.8}),
        ),
        (
            "g.v().has(\"name\", who).property(\"age\", age).values(\"age\")",
            json!({"who": "marko", "age": 30}),
        ),
        ("g.v().has(\"name\", who).drop()", json!({"who": "vadas"})),
        (
            "g.add_v(\"city\").property(\"name\", n).next(); g.v().has_label(\"city\").count()",
            json!({"n": "Oslo"}),
        ),
        (
            "g.create_index(#{label: \"person\", key: p}); 1",
            json!({"p": "name"}),
        ),
    ] {
        let answer = same(&modern, query, params, &options, &playground);
        assert_eq!(answer["ok"], true, "{query}: {answer}");
        assert_eq!(answer["mutated"], true, "{query}: {answer}");
    }
    let mut s = modern();
    let written = gremlin(
        &mut s,
        "g.add_v(\"city\").property(\"name\", n)",
        &json!({"n": "Rome"}),
        &options,
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(written["mutated"], true, "{written}");
    assert_eq!(
        written["changes"],
        json!({"data": true, "schema": false, "definitions": false})
    );
    // A failing text leaves nothing of what it wrote before the failure.
    let before = graph_state(&mut s);
    let failed = gremlin(
        &mut s,
        "g.add_v(\"city\").property(\"name\", n).next(); n / 0",
        &json!({"n": 1}),
        &options,
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["mutated"], false, "{failed}");
    assert_eq!(graph_state(&mut s), before);
}

#[test]
fn the_authorizer_decides_and_a_reading_request_refuses_writes() {
    let options = RunOptions::default();
    let reading = || crate::read_only_authorizer();
    for (query, params) in [
        (
            "g.add_v(\"city\").property(\"name\", n)",
            json!({"n": "Rome"}),
        ),
        ("g.v().has(\"name\", who).drop()", json!({"who": "marko"})),
        (
            "g.add_v(\"city\").property(\"name\", n).next(); 1",
            json!({"n": "Rome"}),
        ),
        (
            "g.define_query(#{name: n, body: \"fn x() { 1 }\"})",
            json!({"n": "x"}),
        ),
    ] {
        let denied = same(&modern, query, params, &options, &reading);
        assert_eq!(denied["ok"], false, "{query}: {denied}");
        assert_eq!(denied["mutated"], false, "{query}: {denied}");
        // The class of the refusal: 2004 permission_denied (title "Permission denied").
        assert_eq!(denied["error"]["code"], 2004, "{query}: {denied}");
    }
    let read = same(
        &modern,
        "g.v().has(\"name\", who).values(\"age\")",
        json!({"who": "josh"}),
        &options,
        &reading,
    );
    assert_eq!(read["results"], json!([32]), "{read}");
    // A policy: no reads of data (a text that only computes still runs), and one without
    // creating data (reads and updates run).
    let no_reads = || -> Arc<dyn Authorizer> {
        Arc::new(AccessPolicy::allow_all().deny(ActionKind::Read, ResourceKind::Data))
    };
    let refused = same(
        &modern,
        "g.v().has_label(l).values(\"name\")",
        json!({"l": "software"}),
        &options,
        &no_reads,
    );
    assert_eq!(refused["ok"], false, "{refused}");
    let computed = same(
        &modern,
        "[l, 1 + 1]",
        json!({"l": "x"}),
        &options,
        &no_reads,
    );
    assert_eq!(computed["results"], json!(["x", 2]), "{computed}");
    let no_creates = || -> Arc<dyn Authorizer> {
        Arc::new(AccessPolicy::allow_all().deny(ActionKind::Create, ResourceKind::Data))
    };
    let created = same(
        &modern,
        "g.add_v(\"city\").property(\"name\", n)",
        json!({"n": "Rome"}),
        &options,
        &no_creates,
    );
    assert_eq!(created["ok"], false, "{created}");
    let updated = same(
        &modern,
        "g.v().has(\"name\", who).property(\"age\", 30).values(\"age\")",
        json!({"who": "marko"}),
        &options,
        &no_creates,
    );
    assert_eq!(updated["results"], json!([30]), "{updated}");
}

#[test]
fn presets_and_script_limits_bound_the_text_and_its_parameters() {
    let options = RunOptions::default();
    let few_operations = || {
        session_with(
            SessionPresets::new().with_limits(ScriptLimits::default().with_max_operations(1_000)),
        )
    };
    let looped = same(
        &few_operations,
        "let n = 0; loop { n += step; }",
        json!({"step": 1}),
        &options,
        &playground,
    );
    assert_eq!(looped["ok"], false, "{looped}");
    let few_traversers = || {
        session_with(
            SessionPresets::new()
                .with_option("traversal.max_traversers", ElementProperty::from(2_i64)),
        )
    };
    let capped = same(
        &few_traversers,
        "g.v().has_label(l)",
        json!({"l": "person"}),
        &options,
        &playground,
    );
    assert_eq!(capped["ok"], false, "{capped}");
    // The size and depth limits bound the parameters as they bound a literal of the text.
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
    for value in [
        json!([1, 2]),
        json!({"a": 1}),
        json!("x".repeat(30)),
        json!([["deep"]]),
    ] {
        let mut s = small();
        let answer = gremlin(
            &mut s,
            "x",
            &json!({ "x": value.clone() }),
            &options,
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(answer["ok"], true, "{value}: {answer}");
    }
    for (value, limit) in [
        (json!([1, 2, 3, 4]), "script.max_array_size"),
        (json!([[1, 2, 3, 4]]), "script.max_array_size"),
        (json!({"a": 1, "b": 2, "c": 3}), "script.max_map_size"),
        (json!("x".repeat(33)), "script.max_string_size"),
        (json!([["x".repeat(33)]]), "script.max_string_size"),
        (json!([[[["deeper"]]]]), "script.max_value_depth"),
    ] {
        let mut s = small();
        let before = graph_state(&mut s);
        let answer = gremlin(
            &mut s,
            "g.add_v(\"city\"); x",
            &json!({ "x": value.clone() }),
            &options,
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(answer["ok"], false, "{value}: {answer}");
        assert!(
            answer["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(limit)),
            "{value}: {answer}"
        );
        assert_eq!(graph_state(&mut s), before, "{value}");
    }
}

#[test]
fn a_cancelled_call_runs_nothing() {
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let mut before = modern();
    let mut after = modern();
    let query = "g.add_v(\"city\").property(\"name\", n)";
    let params = json!({"n": "Rome"});
    let options = RunOptions::default();
    let old = via_let_statements(
        &mut before,
        query,
        &params,
        &options,
        playground(),
        &cancelled,
    );
    let new = gremlin(
        &mut after,
        query,
        &params,
        &options,
        playground(),
        &cancelled,
    );
    assert_eq!(normalized(old), normalized(new.clone()));
    assert_eq!(new["ok"], false, "{new}");
    assert_eq!(graph_state(&mut before), graph_state(&mut after));
}

#[test]
fn the_profile_covers_a_returned_traversal() {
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
        let answer = same(
            &modern,
            "g.v().has(\"age\", P.gt(min)).values(\"name\").order()",
            json!({"min": 28}),
            &options,
            &playground,
        );
        assert!(answer["profile"]["metrics"].is_array(), "{answer}");
        // A computed value has no profile; a failing traversal its partial one.
        let listed = same(
            &modern,
            "g.v().values(\"name\").to_list()",
            json!(null),
            &options,
            &playground,
        );
        assert_eq!(listed["profile"], Value::Null, "{listed}");
        same(
            &modern,
            "g.v().values(\"name\").math(\"_ / 0\")",
            json!(null),
            &options,
            &playground,
        );
    }
    let plain = same(
        &modern,
        "g.v().count()",
        json!(null),
        &RunOptions::default(),
        &playground,
    );
    assert!(plain.get("profile").is_none(), "{plain}");
}

#[test]
fn a_text_counts_in_the_workload_statistics_like_the_script() {
    // Workload statistics need a store: the sample in a memory store.
    let counted = || {
        let mut s = Session::with_presets(SessionPresets::new());
        s.set_memory_stores(true);
        s.load_sample("modern").expect("the modern sample");
        s
    };
    let mut before = counted();
    let mut after = counted();
    let cancel = CancelToken::new();
    for (query, params) in [
        (
            "g.v().has(\"age\", P.gt(min)).values(\"name\")",
            json!({"min": 20}),
        ),
        (
            "g.v().has(\"age\", P.gt(min)).values(\"name\")",
            json!({"min": 30}),
        ),
        (
            "g.v().has(\"age\", P.gt(min)).values(\"name\").to_list()",
            json!({"min": 28}),
        ),
        ("g.v().values(\"name\").math(\"_ / 0\")", json!(null)),
        (
            "g.add_v(\"city\").property(\"name\", n)",
            json!({"n": "Rome"}),
        ),
    ] {
        via_let_statements(
            &mut before,
            query,
            &params,
            &RunOptions::default(),
            playground(),
            &cancel,
        );
        gremlin(
            &mut after,
            query,
            &params,
            &RunOptions::default(),
            playground(),
            &cancel,
        );
    }
    // Every query series with its channel and the counters of the last hour, timings left out.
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
    assert!(new.iter().any(|row| row[2] == 3), "{new:?}");
    assert_eq!(old, new);
}

/// Counts the lookups of the cache of compiled scripts on this thread (its `trace` event).
mod cache_events {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    /// `[hits, misses]` seen so far.
    #[derive(Default)]
    pub(super) struct Counts(AtomicU64, AtomicU64);

    impl Counts {
        pub(super) fn get(&self) -> [u64; 2] {
            [self.0.load(Ordering::SeqCst), self.1.load(Ordering::SeqCst)]
        }
    }

    /// The subscriber: only the cache's events.
    pub(super) struct Counter(pub(super) Arc<Counts>);

    struct Hit(Option<bool>);

    impl Visit for Hit {
        fn record_bool(&mut self, field: &Field, value: bool) {
            if field.name() == "hit" {
                self.0 = Some(value);
            }
        }

        fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
    }

    impl Subscriber for Counter {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "graphersal::script::ast_cache"
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut hit = Hit(None);
            event.record(&mut hit);
            match hit.0 {
                Some(true) => self.0.0.fetch_add(1, Ordering::SeqCst),
                Some(false) => self.0.1.fetch_add(1, Ordering::SeqCst),
                None => 0,
            };
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }
}

#[test]
fn a_text_sent_again_with_other_values_is_not_parsed_again() {
    let counts = Arc::new(cache_events::Counts::default());
    let subscriber = cache_events::Counter(counts.clone());
    // A second live dispatcher: with only one registered, tracing computes a callsite's interest
    // from the default of the thread that hits it first (another test's thread: none).
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    tracing::subscriber::with_default(subscriber, || {
        let mut s = modern();
        let query = "g.V().has(\"person\", \"name\", who).values(\"age\") // S2 cache test";
        let mut ages = Vec::new();
        for who in ["marko", "josh", "peter"] {
            let answer = gremlin(
                &mut s,
                query,
                &json!({ "who": who }),
                &RunOptions::default(),
                playground(),
                &CancelToken::new(),
            );
            ages.push(answer["results"][0].clone());
        }
        assert_eq!(ages, [json!(29), json!(32), json!(35)]);
        // The first call compiled the text, the next two found it.
        assert_eq!(counts.get(), [2, 1]);
        // Another text is compiled once too; an unparsable text is never kept.
        gremlin(
            &mut s,
            "g.v().count() // S2 other text",
            &json!(null),
            &RunOptions::default(),
            playground(),
            &CancelToken::new(),
        );
        assert_eq!(counts.get(), [2, 2]);
        for _ in 0..2 {
            let failed = gremlin(
                &mut s,
                "g.v(. // S2 broken text",
                &json!(null),
                &RunOptions::default(),
                playground(),
                &CancelToken::new(),
            );
            assert_eq!(failed["ok"], false, "{failed}");
        }
        assert_eq!(counts.get(), [2, 4]);
    });
}

/// The session-level timing of the two Gremlin texts the profile harness sends
/// (graphersal-bench `profile/session-profile.sh`, `G_LOOKUP` / `G_HOP2`) through
/// `run_gremlin_text` against the GQL texts of the same rows through `run_gql_text`, on one
/// synthetic graph (10 000 `Person` vertices with an indexed `id`, 10 `KNOWS` edges each), as
/// medians; also the Gremlin texts without `.to_list()` (the traversal returned, its rows written
/// by the client path) and, as the former way, `execute_with_cancel` (`POST /api/ui/execute`)
/// with the value spliced into the text. Run it in release, by hand:
/// `cargo test --release -p graphersal-session --lib client_gremlin_tests::timing -- --ignored --nocapture`.
#[test]
#[ignore = "timing harness, run by hand in release"]
fn timing_of_the_gremlin_texts_against_gql() {
    if crate::skip_on_ci("timing") {
        return;
    }
    let mut s = Session::with_presets(SessionPresets::new());
    s.load_sample("empty").expect("the empty sample");
    let setup = s.run_gql(
        "UNWIND range(0, 9999) AS i INSERT (:Person {id: i, name: 'p' + toString(i), age: i % 80})",
        &json!(null),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(setup["ok"], true, "{setup}");
    let index = gremlin(
        &mut s,
        "g.create_index(#{label: \"Person\", key: \"id\"}); 1",
        &json!(null),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(index["ok"], true, "{index}");
    let edges = s.run_gql(
        "UNWIND range(0, 9999) AS i UNWIND range(1, 10) AS k \
         MATCH (a:Person {id: i}), (b:Person {id: (i * 7 + k * 13) % 10000}) \
         INSERT (a)-[:KNOWS]->(b)",
        &json!(null),
        &RunOptions::default(),
        playground(),
        &CancelToken::new(),
    );
    assert_eq!(edges["ok"], true, "{edges}");
    let median = |mut runs: Vec<f64>| {
        runs.sort_by(f64::total_cmp);
        runs[runs.len() / 2]
    };
    let time = |run: &mut dyn FnMut()| {
        for _ in 0..50 {
            run();
        }
        median(
            (0..400)
                .map(|_| {
                    let started = std::time::Instant::now();
                    run();
                    started.elapsed().as_secs_f64() * 1_000_000.0
                })
                .collect(),
        )
    };
    let options = RunOptions::default();
    let cancel = CancelToken::new();
    for (what, gql, gremlin_texts) in [
        (
            "lookup by id",
            "MATCH (p:Person {id: $id}) RETURN p.name AS name",
            [
                "g.V().has(\"Person\", \"id\", id).values(\"name\").to_list()",
                "g.V().has(\"Person\", \"id\", id).values(\"name\")",
            ],
        ),
        (
            "2-hop distinct count",
            "MATCH (p:Person {id: $id})-[:KNOWS]->()-[:KNOWS]->(f) RETURN count(DISTINCT f) AS c",
            [
                "g.V().has(\"Person\", \"id\", id).out(\"KNOWS\").out(\"KNOWS\").dedup().count().to_list()",
                "g.V().has(\"Person\", \"id\", id).out(\"KNOWS\").out(\"KNOWS\").dedup().count()",
            ],
        ),
    ] {
        let params = json!({"id": 4242});
        let query = query_options_of(&options);
        let gql_answer = s.run_gql(gql, &params, &options, playground(), &cancel);
        let gql_us = time(&mut || {
            let text = s.run_gql_text(gql, &params, &query, playground(), &cancel);
            std::hint::black_box(text.into_body().into_bytes());
        });
        // What a Gremlin client had before: `POST /api/ui/execute` with the value spliced into
        // the text (the playground's answer, parsed on every call).
        let spliced = format!("let id = 4242; {}", gremlin_texts[0]);
        let execute_us = time(&mut || {
            let text = s.execute_with_cancel(&spliced, &options, playground(), &cancel);
            std::hint::black_box(text.into_bytes());
        });
        let mut line = format!(
            "{what}: /api/v1/gql {gql_us:.1} µs, /api/ui/execute (value spliced) {execute_us:.1} µs"
        );
        for text in gremlin_texts {
            let answer = gremlin(&mut s, text, &params, &options, playground(), &cancel);
            assert_eq!(answer["ok"], true, "{text}: {answer}");
            let first_value = |answer: &Value| -> Value {
                match &answer["results"][0] {
                    Value::Object(row) => row.values().next().cloned().unwrap_or(Value::Null),
                    other => other.clone(),
                }
            };
            assert_eq!(
                first_value(&answer),
                first_value(&gql_answer),
                "{text}: {answer} vs {gql_answer}"
            );
            let us = time(&mut || {
                let text = s.run_gremlin_text(text, &params, &query, playground(), &cancel);
                std::hint::black_box(text.into_body().into_bytes());
            });
            line.push_str(&format!(", /api/v1/gremlin `{text}` {us:.1} µs"));
        }
        println!("{line}");
    }
}
