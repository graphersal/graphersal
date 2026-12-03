//! A host evaluating a script text with bound parameters, without splicing any value into the
//! text: `ScriptGraphTraversalSource::eval_from_host` (perf wave 3 S2, behind graphersal-session's
//! `run_gremlin_text` and `POST /api/v1/gremlin`). Every evaluation answers what the same text
//! answers through `eval_value_with_limits` with the same parameters (the `eval_*` entries'
//! binding: a variable per parameter plus the `params` map) and what the text answers after one
//! `let` statement per parameter in a script scope of `graph_scope_with_options`: results,
//! errors, writes and the authorizer's decisions; a parameter is data, whatever text it holds;
//! the parameters are checked against the names a parameter may not take and the engine's
//! limits.
#![cfg(feature = "script")]

use std::collections::HashMap;
use std::sync::Arc;

use graphersal::auth::{AccessPolicy, AllowAll, Authorizer};
use graphersal::prelude::*;
use graphersal::script::rhai::{Dynamic, EvalAltResult};
use graphersal::script::{
    ScriptGraphTraversalSource, ScriptLimits, engine_with_options, eval_value_with_limits,
    materialize_traversals,
};

fn answer(value: Result<Dynamic, Box<EvalAltResult>>, limits: &ScriptLimits) -> String {
    match value.and_then(|value| materialize_traversals(value, 0)) {
        Ok(value) => format!("{value:?}"),
        Err(err) => match *graphersal::script::map_eval_error(err, limits) {
            EvalAltResult::ErrorRuntime(text, _) if text.is_string() => text.to_string(),
            other => format!("Error: {other}"),
        },
    }
}

fn from_host(
    graph: &Arc<Graph>,
    script: &str,
    params: &[(&str, ElementProperty)],
    limits: &ScriptLimits,
    authorizer: Arc<dyn Authorizer>,
) -> String {
    let engine = engine_with_options(limits, authorizer.clone(), &[]);
    let g = ScriptGraphTraversalSource::host_source(graph.clone(), &[], authorizer, false);
    let params = params
        .iter()
        .map(|(name, value)| (CompactString::new(name), value.clone()))
        .collect();
    answer(g.eval_from_host(&engine, script, params), limits)
}

fn through_eval(
    graph: &Arc<Graph>,
    script: &str,
    params: &[(&str, ElementProperty)],
    limits: &ScriptLimits,
    authorizer: Arc<dyn Authorizer>,
) -> String {
    let params: HashMap<String, ElementProperty> = params
        .iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect();
    answer(
        eval_value_with_limits(graph.clone(), script, params, limits, authorizer),
        limits,
    )
}

fn object(entries: &[(&str, ElementProperty)]) -> ElementProperty {
    ElementProperty::Object(Box::new(
        entries.iter().map(|(k, v)| (*k, v.clone())).collect(),
    ))
}

/// Both paths on fresh copies of the modern graph: equal answers, equal graphs after.
fn same(
    script: &str,
    params: &[(&str, ElementProperty)],
    limits: &ScriptLimits,
    authorizer: &dyn Fn() -> Arc<dyn Authorizer>,
) -> String {
    let a = Arc::new(GraphSource::tinkerpop_modern());
    let b = Arc::new(GraphSource::tinkerpop_modern());
    let host = from_host(&a, script, params, limits, authorizer());
    let eval = through_eval(&b, script, params, limits, authorizer());
    assert_eq!(host, eval, "{script}");
    let state = |g: &Arc<Graph>| {
        through_eval(
            g,
            "g.v().order().by(T.id).element_map().to_list()",
            &[],
            &ScriptLimits::default(),
            Arc::new(AllowAll),
        )
    };
    assert_eq!(state(&a), state(&b), "{script}");
    host
}

fn allow_all() -> Arc<dyn Authorizer> {
    Arc::new(AllowAll)
}

#[test]
fn eval_from_host_answers_what_the_eval_entries_answer() {
    let limits = ScriptLimits::default();
    let values = [
        ElementProperty::Null,
        ElementProperty::Boolean(true),
        ElementProperty::from(i64::MIN),
        ElementProperty::from(i64::MAX),
        ElementProperty::from(-0.0_f64),
        ElementProperty::from(2.5_f64),
        ElementProperty::from(""),
        ElementProperty::from("quote \" back\\slash\nline Grüße 🙂"),
        ElementProperty::from("2024-03-02"),
        ElementProperty::Array(vec![1_i64.into(), "a".into(), ElementProperty::Null]),
        object(&[("b", 1_i64.into()), ("a", ElementProperty::Array(vec![]))]),
    ];
    for value in values {
        let out = same(
            "[x, type_of(x), params.x, params]",
            &[("x", value.clone())],
            &limits,
            &allow_all,
        );
        assert!(!out.starts_with("Error"), "{value:?}: {out}");
    }
    for (script, params) in [
        (
            r#"g.V().has("person", "name", who).values("age")"#,
            vec![("who", ElementProperty::from("marko"))],
        ),
        (
            r#"g.v().has("age", P.gt(min)).values("name").order()"#,
            vec![("min", 28_i64.into())],
        ),
        (
            r#"g.add_v("city").property("name", n).values("name")"#,
            vec![("n", "Rome".into())],
        ),
        (
            r#"g.add_v("city").property("name", n).next(); n / 0"#,
            vec![("n", 1_i64.into())],
        ),
        ("g.v(.", vec![]),
        ("missing + 1", vec![]),
        ("[b, a]", vec![("a", 1_i64.into()), ("b", 2_i64.into())]),
    ] {
        same(script, &params, &limits, &allow_all);
    }
}

#[test]
fn a_parameter_is_data_whatever_text_it_holds() {
    for attempt in [
        "\"); g.v().drop(); //",
        "`${g.v().drop().iterate()}`",
        "x\" + g.v().drop().iterate() + \"",
    ] {
        let graph = Arc::new(GraphSource::tinkerpop_modern());
        let out = from_host(
            &graph,
            r#"[x, g.v().has("name", x).count().next()]"#,
            &[("x", attempt.into())],
            &ScriptLimits::default(),
            allow_all(),
        );
        assert_eq!(out, format!("[{attempt:?}, 0]"), "{attempt}");
        assert_eq!(graph.read().vertex_count(), 6);
    }
}

#[test]
fn names_and_values_are_checked_like_the_eval_entries_check_them() {
    let limits = ScriptLimits::default();
    for name in ["g", "params", "P", "1x", "a-b", ""] {
        let out = same(
            r#"g.add_v("x")"#,
            &[(name, 1_i64.into())],
            &limits,
            &allow_all,
        );
        assert!(out.contains("parameter"), "{name}: {out}");
    }
    // The value-depth limit, and the size limits (which the eval entries do not apply to their
    // parameters: checked here alone).
    let small = ScriptLimits::default()
        .with_max_value_depth(3)
        .with_max_array_size(2)
        .with_max_string_size(8);
    let graph = Arc::new(GraphSource::tinkerpop_modern());
    let deep = ElementProperty::Array(vec![ElementProperty::Array(vec![ElementProperty::Array(
        vec![ElementProperty::Array(vec![1_i64.into()])],
    )])]);
    let out = same("x", &[("x", deep)], &small, &allow_all);
    assert!(out.contains("script.max_value_depth"), "{out}");
    for (value, limit) in [
        (
            ElementProperty::Array(vec![1_i64.into(), 2_i64.into(), 3_i64.into()]),
            "script.max_array_size",
        ),
        (ElementProperty::from("123456789"), "script.max_string_size"),
    ] {
        let out = from_host(&graph, "x", &[("x", value)], &small, allow_all());
        assert!(out.contains(limit), "{out}");
    }
    let within = from_host(
        &graph,
        "x",
        &[("x", ElementProperty::from("12345678"))],
        &small,
        allow_all(),
    );
    assert_eq!(within, "\"12345678\"");
}

#[test]
fn the_authorizer_decides_like_for_the_eval_entries() {
    let limits = ScriptLimits::default();
    let read_only = || -> Arc<dyn Authorizer> { Arc::new(AccessPolicy::read_only()) };
    let denied = same(
        r#"g.add_v("city").property("name", n)"#,
        &[("n", "Rome".into())],
        &limits,
        &read_only,
    );
    assert!(denied.contains("Permission denied"), "{denied}");
    let read = same(
        r#"g.v().has("name", who).values("age")"#,
        &[("who", "josh".into())],
        &limits,
        &read_only,
    );
    assert_eq!(read, "[32]");
}
