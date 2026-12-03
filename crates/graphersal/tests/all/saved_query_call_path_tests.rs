//! The saved-query call path of perf wave 3 S1b: a date or time value is an argument of a
//! script's `g.query(name, #{..})` like any other value (book page "Saved Queries"; the host call
//! `query_from_host` already took it), typed exactly as the host call types it; the compiled-body
//! cache reads a called definition borrowed and keeps up with every change of it (a new default,
//! a redefinition, a rollback, the same name in several graphs on one thread); and
//! `write_script_results_json` writes the results of a script value as the value JSON of the
//! values `script_value_to_property` gives.
#![cfg(all(feature = "script", feature = "serde"))]

use std::sync::Arc;

use graphersal::auth::{AllowAll, Authorizer};
use graphersal::prelude::*;
use graphersal::script::rhai::{Dynamic, Engine, EvalAltResult};
use graphersal::script::{
    ScriptGraphTraversalSource, ScriptLimits, engine_with_options, eval_value, eval_value_atomic,
    graph_scope_with_options, materialize_traversals, script_value_to_property,
    write_script_results_json,
};
use serde_json::Value;

fn engine() -> Engine {
    engine_with_options(&ScriptLimits::default(), Arc::new(AllowAll), &[])
}

fn answer(value: Result<Dynamic, Box<EvalAltResult>>) -> Result<String, String> {
    value
        .and_then(|value| materialize_traversals(value, 0))
        .map(|value| format!("{value:?}"))
        .map_err(|err| {
            let err = graphersal::script::map_eval_error(err, &ScriptLimits::default());
            match *err {
                EvalAltResult::ErrorRuntime(text, _) if text.is_string() => text.to_string(),
                other => format!("Error: {other}"),
            }
        })
}

/// `script` evaluated with the graph's `g` (allow-all authorizer).
fn script(graph: &Arc<Graph>, script: &str) -> Result<String, String> {
    let mut scope = graph_scope_with_options(graph.clone(), &[], Arc::new(AllowAll));
    answer(engine().eval_with_scope::<Dynamic>(&mut scope, script))
}

/// The saved query `name` called by a host with `args`.
fn host(
    graph: &Arc<Graph>,
    name: &str,
    args: Vec<(&str, ElementProperty)>,
) -> Result<String, String> {
    let authorizer: Arc<dyn Authorizer> = Arc::new(AllowAll);
    let g = ScriptGraphTraversalSource::host_source(graph.clone(), &[], authorizer, false);
    let args = args
        .into_iter()
        .map(|(name, value)| (CompactString::new(name), value))
        .collect();
    answer(g.query_from_host(&engine(), name, args))
}

/// The value of a script expression as data (`date("2024-03-02")` -> a temporal value).
fn value_of(expression: &str) -> ElementProperty {
    let value = engine()
        .eval::<Dynamic>(expression)
        .unwrap_or_else(|err| panic!("{expression}: {err}"));
    script_value_to_property(value, 0).expect("a data value")
}

fn define(graph: &Arc<Graph>, definitions: &str) {
    let _ =
        eval_value(graph.clone(), definitions).unwrap_or_else(|err| panic!("{definitions}: {err}"));
}

#[test]
fn a_date_or_time_argument_is_a_value_in_a_script_call_like_in_a_host_call() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let formats = [
        ("date", r#"date("2024-03-02")"#, "2024-03-02"),
        (
            "date-time",
            r#"datetime("2024-05-01T09:30:00+02:00")"#,
            "2024-05-01T09:30:00+02:00",
        ),
        (
            "local-date-time",
            r#"localdatetime("2024-05-01T09:30:00")"#,
            "2024-05-01T09:30:00",
        ),
        ("time", r#"time("09:30:00")"#, "09:30:00"),
        (
            "offset-time",
            r#"offsettime("09:30:00+02:00")"#,
            "09:30:00+02:00",
        ),
        ("duration", r#"duration("P1Y2M3DT4H")"#, "P1Y2M3DT4H"),
    ];
    for (index, (format, constructor, text)) in formats.iter().enumerate() {
        let name = format!("echo{index}");
        define(
            &graph,
            &format!(
                r#"g.define_query(#{{name: "{name}",
                    params: #{{x: #{{schema: #{{type: "string", format: "{format}"}}}}}},
                    body: "fn {name}(x) {{ [x, type_of(x)] }}"}})"#
            ),
        );
        let in_script = script(
            &graph,
            &format!(r#"g.query("{name}", #{{x: {constructor}}})"#),
        );
        let from_host = host(&graph, &name, vec![("x", value_of(constructor))]);
        assert!(in_script.is_ok(), "{format}: {in_script:?}");
        assert_eq!(in_script, from_host, "{format}");
        // The text of the declared format is coerced to the same value on both paths.
        let as_text = script(&graph, &format!(r#"g.query("{name}", #{{x: "{text}"}})"#));
        assert_eq!(as_text, in_script, "{format}: the text {text}");
        assert_eq!(
            host(&graph, &name, vec![("x", ElementProperty::from(*text))]),
            in_script,
            "{format}"
        );
        // A value of another temporal type is refused the same way on both paths.
        let (_, other, _) = formats[(index + 1) % formats.len()];
        let refused = script(&graph, &format!(r#"g.query("{name}", #{{x: {other}}})"#));
        assert!(refused.is_err(), "{format} <- {other}: {refused:?}");
        assert!(
            refused.as_ref().unwrap_err().contains("Type mismatch"),
            "{refused:?}"
        );
        assert_eq!(refused, host(&graph, &name, vec![("x", value_of(other))]));
    }
    // Inside lists and maps too, and through a traversal of the body.
    define(
        &graph,
        r#"g.define_query(#{name: "dates", params: #{xs: "array", m: "object"},
            body: "fn dates(xs, m) { [type_of(xs[0]), type_of(m.at), g.inject(xs[0], m.at).to_list()] }"})"#,
    );
    let in_script = script(
        &graph,
        r#"g.query("dates", #{xs: [date("2024-03-02")], m: #{at: time("09:30:00")}})"#,
    );
    assert!(
        in_script
            .as_ref()
            .is_ok_and(|text| text.starts_with(r#"["date", "time", ["#)),
        "{in_script:?}"
    );
    assert_eq!(
        in_script,
        host(
            &graph,
            "dates",
            vec![
                (
                    "xs",
                    ElementProperty::Array(vec![value_of(r#"date("2024-03-02")"#)])
                ),
                ("m", value_of(r#"#{at: time("09:30:00")}"#)),
            ]
        )
    );
    // Still refused: what is not data.
    let traversal = script(&graph, r#"g.query("echo0", #{x: g.v().count()})"#);
    assert!(
        traversal
            .as_ref()
            .is_err_and(|err| err.contains("is not a data value")),
        "{traversal:?}"
    );
}

#[test]
fn a_call_meets_every_change_of_its_definition() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let define_top = |default: i64, body: &str| {
        define(
            &graph,
            &format!(
                r#"g.define_query(#{{name: "top",
                    params: #{{n: #{{schema: #{{type: "integer"}}, default: {default}}}}},
                    body: "fn top(n) {{ {body} }}"}})"#
            ),
        );
    };
    define_top(1, "n");
    assert_eq!(script(&graph, r#"g.query("top")"#), Ok("1".into()));
    // The same body with another default: the new default, from the same compiled body.
    define_top(2, "n");
    assert_eq!(script(&graph, r#"g.query("top")"#), Ok("2".into()));
    assert_eq!(host(&graph, "top", vec![]), Ok("2".into()));
    // Another body.
    define_top(2, "n * 10");
    assert_eq!(script(&graph, r#"g.query("top")"#), Ok("20".into()));
    // Back to an earlier definition (still cached): that one.
    define_top(1, "n");
    assert_eq!(host(&graph, "top", vec![]), Ok("1".into()));
    // A redefinition rolled back: the call inside the unit meets it, the call after the old one.
    let rolled_back = eval_value_atomic(
        graph.clone(),
        r#"
        g.define_query(#{name: "top", params: #{n: #{schema: #{type: "integer"}, default: 3}},
            body: "fn top(n) { n + 100 }"});
        let inside = g.query("top");
        if inside != 103 { throw "the unit did not meet its own definition: " + inside; }
        throw "roll back";
        "#,
        Default::default(),
        &ScriptLimits::default(),
        Arc::new(AllowAll),
    );
    assert!(
        rolled_back
            .as_ref()
            .is_err_and(|err| err.to_string().contains("roll back")),
        "{rolled_back:?}"
    );
    assert_eq!(script(&graph, r#"g.query("top")"#), Ok("1".into()));
    // Dropped: not found, though its compiled body is still cached.
    define(&graph, r#"g.drop_query("top")"#);
    let dropped = script(&graph, r#"g.query("top")"#);
    assert!(dropped.is_err(), "{dropped:?}");
    assert_eq!(dropped, host(&graph, "top", vec![]));
}

#[test]
fn one_name_in_many_graphs_calls_each_graphs_own_body_on_one_thread() {
    // More graphs than the cache keeps definitions of one name, called in turns.
    let graphs: Vec<Arc<Graph>> = (0..7)
        .map(|i| {
            let graph = Arc::new(GraphSource::tinkerpop_modern());
            define(
                &graph,
                &format!(
                    r#"g.define_query(#{{name: "which", params: #{{x: #{{schema: #{{type: "integer"}}, default: {i}}}}},
                        body: "fn which(x) {{ [x, {i}] }}"}})"#
                ),
            );
            graph
        })
        .collect();
    for round in 0..3 {
        for (i, graph) in graphs.iter().enumerate() {
            let expected = format!("[{i}, {i}]");
            assert_eq!(
                script(graph, r#"g.query("which")"#),
                Ok(expected.clone()),
                "round {round}"
            );
            assert_eq!(host(graph, "which", vec![]), Ok(expected), "round {round}");
        }
        for (i, graph) in graphs.iter().enumerate().rev() {
            let expected = format!("[{round}, {i}]");
            assert_eq!(
                host(
                    graph,
                    "which",
                    vec![("x", ElementProperty::from(round as i64))]
                ),
                Ok(expected),
                "round {round}"
            );
        }
    }
}

/// What `write_script_results_json` must write for `value`: the results as
/// `script_value_to_property` gives them (`()` none, an array its items, else the value), each
/// as `ElementProperty`'s value JSON.
fn reference_results(value: Dynamic) -> Result<Value, String> {
    if value.is_unit() {
        return Ok(Value::Array(Vec::new()));
    }
    let is_list = value.is_array();
    let property = script_value_to_property(value, 0).map_err(|err| err.to_string())?;
    let results = match property {
        ElementProperty::Array(items) if is_list => items,
        other => vec![other],
    };
    serde_json::to_value(&results).map_err(|err| err.to_string())
}

#[test]
fn script_results_are_written_as_the_values_json_of_their_properties() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    for expression in [
        "()",
        "42",
        "-7",
        "2.5",
        "1.0",
        "-0.0",
        "1e300",
        "true",
        r#""text with \"quotes\", \\ and \n""#,
        "'c'",
        "[]",
        "[1, 2.5, \"x\", true, (), [1, [2]], #{a: 1}]",
        "#{}",
        "#{b: 1, a: [1, #{c: ()}], \"odd key\": \"v\"}",
        "[[[[]]]]",
        r#"date("2024-03-02")"#,
        r#"[datetime("2024-05-01T09:30:00+02:00"), duration("PT5M"), time("09:30:00")]"#,
        r#"UUID.from_string("8f9b6a54-0b4e-4b1c-9d2a-5a0f5c1e2d3b")"#,
        "g.v(1).next()",
        "g.v().to_list()",
        "g.e().to_list()",
        "g.v(1).out().path().to_list()",
        "g.v().value_map().to_list()",
        "g.v().group().by(T.label).by(__.count()).next()",
        "g.v().has_label(\"person\").project(\"n\", \"a\").by(\"name\").by(\"age\").to_list()",
        r#"[g.v(1).next(), #{e: g.v(1).out_e("knows").order().by(T.id).next()}]"#,
        "[Direction.OUT, T.id]",
        "[g.v().count()]",
    ] {
        let value = eval_value(graph.clone(), expression)
            .unwrap_or_else(|err| panic!("{expression}: {err}"));
        let expected =
            reference_results(value.clone()).unwrap_or_else(|err| panic!("{expression}: {err}"));
        let mut out = String::new();
        write_script_results_json(&value, 0, &mut out)
            .unwrap_or_else(|err| panic!("{expression}: {err}"));
        let written: Value =
            serde_json::from_str(&out).unwrap_or_else(|err| panic!("{expression}: {err}: {out}"));
        assert_eq!(written, expected, "{expression}: {out}");
    }
}

#[test]
fn non_finite_floats_are_written_typed_and_too_deep_values_refused_like_the_conversion() {
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let value = eval_value(
        graph.clone(),
        "[0.0 / 0.0, 1.0 / 0.0, -1.0 / 0.0, #{x: 0.0 / 0.0}]",
    )
    .expect("floats");
    let mut out = String::new();
    write_script_results_json(&value, 0, &mut out).expect("written");
    assert_eq!(
        out,
        r#"[{"@type":"g:Double","@value":"NaN"},{"@type":"g:Double","@value":"Infinity"},{"@type":"g:Double","@value":"-Infinity"},{"x":{"@type":"g:Double","@value":"NaN"}}]"#
    );
    // Nested deeper than the limit: the conversion's error, at every limit.
    let deep = eval_value(
        graph.clone(),
        "let x = 1; for i in 0..20 { x = [x]; } let m = #{}; m.v = x; [m]",
    )
    .expect("a deep value");
    let mut outcomes = Vec::new();
    for max in [1, 5, 21, 22, 23] {
        let mut out = String::new();
        let written = write_script_results_json(&deep, max, &mut out).map_err(|e| e.to_string());
        let converted = script_value_to_property(deep.clone(), max).map_err(|e| e.to_string());
        match (&written, &converted) {
            (Ok(()), Ok(_)) => {}
            (Err(a), Err(b)) => assert_eq!(a, b, "max {max}"),
            _ => panic!("max {max}: written {written:?}, converted {converted:?}"),
        }
        outcomes.push(written.is_ok());
    }
    // 22 levels: an outer list, a map and 20 lists.
    assert_eq!(outcomes, [false, false, false, true, true]);
}
